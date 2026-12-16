//! The worker is a temporary copy of the signed bridge. The old root EXE remains
//! the recovery entry point until the bundled Python interpreter survives startup.
use super::*;
use crate::extensions::{file_operations, install_transaction as tx, process_job::ProcessJob};
use std::{
    env,
    io::Write,
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    process::{Command, Stdio},
    time::Duration,
};
use tokio::time::{sleep, timeout};
use windows_sys::Win32::{
    System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED},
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

// The native CMD uses "start" for pythonw, so its exit status cannot establish
// readiness. Only accept the bundled interpreter launched by this job.
async fn observe_python(root: &Path, job: &ProcessJob) -> Result<()> {
    let python = root.join(BASE).join("python").canonicalize()?;
    let interpreter = loop {
        ensure!(!job.is_empty()?, "HTTP app exited before startup completed");
        let mut processes = sysinfo::System::new();
        crate::utils::process::refresh_process_exes(&mut processes);
        let mut found = None;
        for (pid, process) in processes.processes() {
            let Some(exe) = process.exe() else { continue };
            if !exe.file_name().is_some_and(|name| {
                name.eq_ignore_ascii_case("pythonw.exe") || name.eq_ignore_ascii_case("python.exe")
            }) {
                continue;
            }
            if let Some(member) = job.member(pid.as_u32())? {
                if exe.parent().and_then(|p| p.canonicalize().ok()).as_ref() == Some(&python) {
                    found = Some(member);
                    break;
                }
            }
        }
        if let Some(member) = found {
            break member;
        }
        sleep(Duration::from_millis(250)).await;
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    loop {
        ensure!(
            interpreter.running(),
            "Bundled Python exited during startup"
        );
        if tokio::time::Instant::now() >= deadline {
            return Ok(());
        }
        sleep(Duration::from_millis(250)).await;
    }
}

pub(super) async fn probe(root: &Path, job: &ProcessJob) -> Result<()> {
    let next = safe_join(root, &format!("{TASK_DIR}/staged/{EXE}"))?;
    verify_signer(&root.join(EXE), &next)?;
    let mut cmd = tokio::process::Command::new(system("cmd.exe")?);
    cmd.current_dir(root)
        .args(["/d", "/c", r".\ok-nte.cmd"])
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    let mut child = cmd.spawn()?;
    if let Err(err) = job.attach_and_resume(&child) {
        let _ = child.kill().await;
        return Err(err.into());
    }
    timeout(Duration::from_secs(120), observe_python(root, job))
        .await
        .context("HTTP app startup timed out")??;
    file_operations::replace_file(&next, &root.join(EXE), "Commit HTTP launcher", &|| false)?;
    // The atomic EXE replacement is the point of no return. Never roll back
    // the new body under a native launcher, even if cleanup fails.
    Ok(())
}

async fn execute(root: &Path) -> Result<()> {
    ensure!(tx::replacement_pending(root), "Missing migration journal");
    let task = safe_join(root, TASK_DIR)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(task.join("handoff.lock"))?;
    let mut message = Vec::new();
    use std::io::Read;
    std::io::stdin().take(7).read_to_end(&mut message)?;
    ensure!(
        message == b"commit",
        "Migration was not authorized by the running launcher"
    );
    let job = ProcessJob::new()?;
    if let Err(error) = probe(root, &job).await {
        let _ = job.terminate();
        let _ = timeout(Duration::from_secs(10), job.wait_empty()).await;
        drop(lock);
        tx::recover(root)?;
        return Err(error);
    }
    let release = job.release();
    file_operations::atomic_write(&task.join("committed"), b"1")?;
    drop(lock);
    tx::retire(root)?;
    tx::cleanup(root)?;
    release.context("The HTTP package is installed. Restart the application.")
}

pub(crate) async fn run() {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    if exe.file_name().is_none_or(|name| name != WORKER) {
        return;
    }
    let Some(root) = exe.parent() else {
        return;
    };
    if let Err(err) = execute(root).await {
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
