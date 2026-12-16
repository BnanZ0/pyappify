//! The worker is a temporary copy of the signed bridge. The old root EXE remains
//! the recovery entry point until the signed upstream launcher replaces it.
use super::*;
use crate::extensions::{file_operations, install_transaction as tx};
use std::{
    env,
    io::Write,
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    process::{Command, Stdio},
    time::Duration,
};
use tokio::time::sleep;
use windows_sys::Win32::{
    System::Threading::CREATE_NO_WINDOW,
    UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR},
};

const WORKER: &str = ".ok-nte-http-handoff.exe";

fn system(exe: &str) -> Result<std::path::PathBuf> {
    Ok(
        std::path::PathBuf::from(env::var_os("SystemRoot").context("Missing SystemRoot")?)
            .join("System32")
            .join(exe),
    )
}

pub(super) fn verify_signer(current: &Path, next: &Path) -> Result<()> {
    // Fail closed on certificate rotation until both releases are signed with the same key.
    let status = Command::new(system(r"WindowsPowerShell\v1.0\powershell.exe")?)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"
            $ErrorActionPreference = 'Stop'
            $old = Get-AuthenticodeSignature -LiteralPath $env:BRIDGE_EXE
            $new = Get-AuthenticodeSignature -LiteralPath $env:HTTP_EXE
            if ($old.Status -ne 'Valid' -or $new.Status -ne 'Valid' -or
                $old.SignerCertificate.Thumbprint -ne $new.SignerCertificate.Thumbprint) { exit 1 }
        "#,
        ])
        .env("PSModulePath", system(r"WindowsPowerShell\v1.0\Modules")?)
        .env("BRIDGE_EXE", current)
        .env("HTTP_EXE", next)
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    ensure!(
        status.success(),
        "Invalid HTTP launcher signature or unexpected signing certificate"
    );
    Ok(())
}

pub(super) async fn start(root: &Path, archive: &Path, downloaded: bool) -> Result<()> {
    let current = env::current_exe()?;
    ensure!(
        current.canonicalize()? == root.join(EXE).canonicalize()?,
        "Run the original ok-nte.exe to migrate"
    );
    let worker = safe_join(root, WORKER)?;
    // Never overwrite a pre-existing file or follow a link at this path.
    if worker.exists() {
        ensure!(
            digest(File::open(&worker)?)? == digest(File::open(&current)?)?,
            "Conflicting handoff file"
        );
        fs::remove_file(&worker)?;
    }
    let mut target = File::create_new(&worker)?;
    io::copy(&mut File::open(current)?, &mut target)?;
    target.sync_all()?;
    drop(target);
    let mut child = Command::new(&worker)
        .current_dir(root)
        .arg("--http-handoff")
        .stdin(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let lock = root.join(TASK_DIR).join("handoff.lock");
    for _ in 0..200 {
        if child.try_wait()?.is_some() {
            anyhow::bail!("HTTP handoff failed to start");
        }
        if lock.exists() {
            if downloaded {
                let _ = fs::remove_file(archive);
            }
            let mut pipe = child.stdin.take().context("Missing migration pipe")?;
            pipe.write_all(b"commit")?;
            // The worker waits for EOF before touching the installed application.
            std::process::exit(0);
        }
        sleep(Duration::from_millis(50)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    anyhow::bail!("HTTP handoff timed out")
}

fn replace_launcher(root: &Path, input: impl io::Read) -> Result<()> {
    use std::io::Read;
    let mut message = Vec::new();
    input.take(7).read_to_end(&mut message)?;
    ensure!(
        message == b"commit",
        "Migration was not authorized by the running launcher"
    );
    let next = safe_join(root, &format!("{TASK_DIR}/staged/{EXE}"))?;
    let current = safe_join(root, EXE)?;
    verify_signer(&current, &next)?;
    file_operations::replace_file(&next, &current, "Commit HTTP launcher", &|| false)
}

pub(super) fn execute(root: &Path, input: impl io::Read) -> Result<std::process::Child> {
    ensure!(tx::replacement_pending(root), "Missing migration journal");
    let task = safe_join(root, TASK_DIR)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(task.join("handoff.lock"))?;
    if let Err(error) = replace_launcher(root, input) {
        drop(lock);
        tx::recover(root).context("Failed to restore the frozen installation")?;
        return Err(error);
    }

    // Replacing the root EXE commits the installation. Neither startup nor
    // backup cleanup may roll the body back under the upstream launcher.
    let marked = file_operations::atomic_write(&task.join("committed"), b"1");
    drop(lock);
    let launched = Command::new(root.join(EXE))
        .current_dir(root)
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    if let Err(error) = marked
        .and_then(|_| tx::retire(root))
        .and_then(|_| tx::cleanup(root))
    {
        tracing::warn!("HTTP installation committed, backup cleanup failed: {error:#}");
    }
    launched.context(
        "HTTP installation completed. If startup fails, run ok-nte.exe --repair or reinstall",
    )
}

pub(crate) fn run() {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    if exe.file_name().is_none_or(|name| name != WORKER) {
        return;
    }
    let Some(root) = exe.parent() else {
        return;
    };
    if let Err(err) = execute(root, io::stdin().lock()) {
        let message = format!("HTTP migration: {err:#}\nRestart ok-nte.exe.\0")
            .encode_utf16()
            .collect::<Vec<_>>();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                message.as_ptr(),
                windows_sys::w!("ok-nte"),
                MB_ICONERROR,
            );
        }
    }
    // Windows locks this image until exit. Only remove the exact worker copy,
    // even if another migration starts before the cleanup process runs.
    if let (Ok(shell), Ok(hash)) = (
        system(r"WindowsPowerShell\v1.0\powershell.exe"),
        File::open(&exe)
            .map_err(anyhow::Error::from)
            .and_then(digest),
    ) {
        let _ = Command::new(shell)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                r#"
                $p = [Diagnostics.Process]::GetProcessById([int]$env:BRIDGE_PID) 2>$null
                if ($p) { $p.WaitForExit() }
                if ((Get-FileHash -LiteralPath $env:BRIDGE_WORKER).Hash -eq $env:BRIDGE_HASH) {
                    Remove-Item -LiteralPath $env:BRIDGE_WORKER
                }
            "#,
            ])
            .env("BRIDGE_PID", std::process::id().to_string())
            .env("BRIDGE_WORKER", exe)
            .env("BRIDGE_HASH", hash)
            .env_remove("PSModulePath")
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}
