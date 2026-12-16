//! One-way handoff to the native ok-nte HTTP distribution.
use super::api::Release;
use crate::{
    app::App,
    extensions::{
        cancellation::{app_operation_cancelled, ensure_app_operation_not_cancelled},
        file_operations::{key, read_json, relative, safe_join},
        install_transaction::{InstallTransaction, TASK_DIR},
    },
    frozen::program_files::{migrate_users, ProgramFiles},
};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Seek},
    path::Path,
};
use zip::ZipArchive;

#[cfg(windows)]
pub(crate) mod handoff;

const BASE: &str = "data/apps/ok-nte";
const MANIFEST: &str = "pyappify-package.json";
const EXE: &str = "ok-nte.exe";
const COMMANDS: [&str; 2] = ["ok-nte.cmd", "ok-nte-updater.cmd"];

#[derive(Debug, PartialEq)]
pub(super) enum Format {
    Frozen,
    Http,
}

pub(super) fn classify(path: &Path, app: &str) -> Result<Format> {
    let zip = ZipArchive::new(File::open(path)?)?;
    let frozen = format!("data/apps/{app}/working/pyappify-files.json");
    let http = format!("{app}/data/apps/{app}/{MANIFEST}");
    let mut route = None;
    for name in zip.file_names() {
        ensure!(
            !name.eq_ignore_ascii_case("changes.json"),
            "A complete ZIP is required"
        );
        let format = if name == frozen {
            Format::Frozen
        } else if name == http {
            Format::Http
        } else {
            continue;
        };
        ensure!(route.replace(format).is_none(), "Conflicting ZIP formats");
    }
    route.context("Unrecognized complete ZIP")
}

#[derive(Deserialize)]
struct Record {
    size: u64,
    sha256: String,
}
#[derive(Deserialize)]
struct Package {
    format: u32,
    app: String,
    profile: String,
    platform: String,
    version: String,
    update: serde_json::Value,
    files: BTreeMap<String, Record>,
}

impl Package {
    fn validate(&self, target: &str) -> Result<ProgramFiles> {
        ensure!(
            self.format == 1
                && self.app == "ok-nte"
                && self.profile == "China"
                && self.platform == "win32"
                && self.version == target,
            "Wrong HTTP package identity"
        );
        // Upstream uses stable when the optional channel field is omitted.
        let sources = self.update["sources"]
            .as_array()
            .context("Missing HTTP sources")?;
        ensure!(
            matches!(sources.as_slice(), [source]
            if source["type"] == "mirrorchyan" && source["rid"] == "ok-nte-zip"
                && source.get("channel").is_none_or(|v| v == "stable")),
            "Unexpected HTTP update source"
        );
        for path in [
            "python/python.exe",
            "python/pythonw.exe",
            "working/main.py",
            "working/pyappify.yml",
            "pyappify-launcher.exe",
        ] {
            ensure!(
                self.files.contains_key(path),
                "Missing HTTP program file: {path}"
            );
        }
        ProgramFiles::new(
            self.files
                .keys()
                .filter_map(|name| name.strip_prefix("working/").map(str::to_owned)),
        )
    }
}

fn digest(mut input: impl io::Read) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut input, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn extract(mut zip: ZipArchive<File>, staged: &Path, version: &str) -> Result<ProgramFiles> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide = staged
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let mut free = 0;
        if unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        for i in 0..zip.len() {
            free = free
                .checked_sub(zip.by_index_raw(i)?.size())
                .context("Not enough space for HTTP package")?;
        }
    }
    let prefix = format!("ok-nte/{BASE}/");
    let mut meta: Package = read_json(
        zip.by_name(&format!("{prefix}{MANIFEST}"))?,
        64 * 1024 * 1024,
    )?;
    let program = meta.validate(version)?;
    let mut seen = BTreeSet::new();
    let mut required = BTreeSet::from([EXE, COMMANDS[0], COMMANDS[1], "data/apps/ok-nte/app.json"]);
    for i in 0..zip.len() {
        ensure_app_operation_not_cancelled()?;
        let mut entry = zip.by_index(i)?;
        ensure!(
            !entry.is_symlink() && !entry.encrypted(),
            "Invalid HTTP ZIP entry"
        );
        let name = entry.name().trim_end_matches('/').to_owned();
        relative(&name)?;
        ensure!(seen.insert(key(&name)), "Duplicate HTTP path: {name}");
        if entry.is_dir() {
            continue;
        }
        let path = name
            .strip_prefix("ok-nte/")
            .context("Wrong HTTP ZIP root")?;
        let record = if required.remove(path) || name == format!("{prefix}{MANIFEST}") {
            None
        } else {
            let rel = name
                .strip_prefix(&prefix)
                .context("Unexpected HTTP root file")?;
            // Only the manifest may authorize other files inside the app directory.
            ensure!(
                !matches!(rel, "app.json" | "update-settings.json"),
                "Unexpected state file"
            );
            let record = meta.files.remove(rel).context("Unlisted HTTP file")?;
            ensure!(record.size == entry.size(), "Invalid size for {rel}");
            Some(record)
        };
        let target = safe_join(staged, path)?;
        fs::create_dir_all(target.parent().unwrap())?;
        let mut output = File::create_new(&target)?;
        let bytes = io::copy(&mut entry, &mut output)?;
        ensure!(bytes == entry.size(), "Incomplete file: {path}");
        drop(output);
        if let Some(record) = record {
            ensure!(
                digest(File::open(target)?)? == record.sha256,
                "Invalid checksum for {path}"
            );
        }
    }
    ensure!(
        required.is_empty() && meta.files.is_empty(),
        "Incomplete HTTP ZIP"
    );
    let app = staged.join(BASE);
    let state: serde_json::Value = read_json(File::open(app.join("app.json"))?, 4 * 1024 * 1024)?;
    ensure!(
        state["current_profile"] == "China",
        "Wrong HTTP startup profile"
    );
    let config: serde_yaml::Value =
        serde_yaml::from_reader(File::open(app.join("working/pyappify.yml"))?)?;
    let profiles = config["profiles"]
        .as_sequence()
        .context("Missing HTTP profiles")?;
    ensure!(
        config["name"] == "ok-nte"
            && profiles.len() == 1
            && profiles[0]["name"] == "China"
            && profiles[0]["main_script"] == "main.py",
        "Invalid HTTP entry point"
    );
    ensure!(
        digest(File::open(staged.join(EXE))?)?
            == digest(File::open(app.join("pyappify-launcher.exe"))?)?,
        "HTTP launcher copies differ"
    );
    Ok(program)
}

pub(super) async fn migrate(
    root: &Path,
    path: &Path,
    previous: &App,
    rid: &str,
    release: &Release,
) -> Result<()> {
    ensure!(
        previous.name == "ok-nte"
            && rid == "ok-nte-zip"
            && previous.installed
            && previous.installed_source() == super::UpdateSource::Mirrorchyan,
        "Expected an installed frozen ok-nte"
    );
    let sha = release
        .sha256
        .clone()
        .context("HTTP migration requires the complete ZIP SHA256")?;
    let version = release.version_name.clone();
    let rollback = serde_json::to_string(&previous.configuration())?;
    let dir = root.to_owned();
    let archive = path.to_owned();
    let (mut transaction, program) = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut file = File::open(archive)?;
        ensure!(
            digest(&mut file)?.eq_ignore_ascii_case(&sha),
            "Invalid HTTP ZIP checksum"
        );
        file.rewind()?;
        let task = safe_join(&dir, TASK_DIR)?;
        fs::create_dir(&task)?;
        let staged = task.join("staged");
        fs::create_dir(&staged)?;
        let program = extract(ZipArchive::new(file)?, &staged, &version)?;
        #[cfg(windows)]
        handoff::verify_signer(&dir.join(EXE), &staged.join(EXE))?;
        Ok((InstallTransaction::new(&dir, "ok-nte")?, program))
    })
    .await??;
    crate::app_service::ensure_app_stopped_for_update(&previous.name).await?;
    crate::extensions::cancellation::begin_commit()?;
    let dir = root.to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let old = safe_join(&dir, &format!("{BASE}/working"))?;
        let new = safe_join(&dir, &format!("{TASK_DIR}/staged/{BASE}/working"))?;
        migrate_users(
            &old,
            &new,
            &ProgramFiles::read(&old)?,
            &program,
            app_operation_cancelled,
        )?;
        transaction.replace(BASE)?;
        for cmd in COMMANDS {
            transaction.replace(cmd)?;
        }
        transaction.apply_preparation(&rollback, app_operation_cancelled)
    })
    .await??;
    #[cfg(windows)]
    return handoff::start(root, path, release.url.is_some()).await;
    #[cfg(not(windows))]
    anyhow::bail!("HTTP handoff requires Windows")
}

#[cfg(test)]
mod tests;
