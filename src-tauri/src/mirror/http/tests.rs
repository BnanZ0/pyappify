use super::*;
use crate::extensions::install_transaction as tx;
use std::{io::Write, path::PathBuf};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("http-test-{:x}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn zip(&self, files: &[(&str, &[u8])]) -> PathBuf {
        let path = self.0.join("candidate.zip");
        let mut out = zip::ZipWriter::new(File::create(&path).unwrap());
        for &(name, data) in files {
            out.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            out.write_all(data).unwrap();
        }
        out.finish().unwrap();
        path
    }

    fn package(&self, edit: impl FnOnce(&mut serde_json::Value)) -> PathBuf {
        let mut meta = serde_json::json!({
            "format":1,"app":"ok-nte","profile":"China","platform":"win32","version":"v2.0.0",
            "update":{"sources":[{"type":"mirrorchyan","rid":"ok-nte-zip","channel":"stable"}]},
            "files":{}
        });
        let payload = [
            ("working/main.py", "print('ok')"),
            (
                "working/pyappify.yml",
                "name: ok-nte\nprofiles:\n  - name: China\n    main_script: main.py\n",
            ),
            ("python/python.exe", "python"),
            ("python/pythonw.exe", "pythonw"),
            ("pyappify-launcher.exe", "launcher"),
        ];
        let mut files = vec![];
        for (name, data) in payload {
            meta["files"][name] =
                serde_json::json!({"size":data.len(),"sha256":digest(data.as_bytes()).unwrap()});
            files.push((format!("ok-nte/{BASE}/{name}"), data.as_bytes()));
        }
        edit(&mut meta);
        let json = serde_json::to_vec(&meta).unwrap();
        files.push((format!("ok-nte/{BASE}/{MANIFEST}"), &json));
        files.push((
            format!("ok-nte/{BASE}/app.json"),
            br#"{"current_profile":"China"}"#,
        ));
        files.push(("ok-nte/ok-nte.exe".into(), b"launcher"));
        for cmd in COMMANDS {
            files.push((format!("ok-nte/{cmd}"), b"new"));
        }
        self.zip(
            &files
                .iter()
                .map(|(s, b)| (s.as_str(), *b))
                .collect::<Vec<_>>(),
        )
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_probe_requires_a_surviving_bundled_interpreter_without_app_signals() {
    use crate::extensions::process_job::ProcessJob;
    let f = Fixture::new();
    let root = &f.0;
    let signed = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
    let staged = root.join(TASK_DIR).join("staged");
    fs::create_dir_all(&staged).unwrap();
    fs::copy(&signed, root.join(EXE)).unwrap();
    fs::copy(&signed, staged.join(EXE)).unwrap();
    // Use a signed Windows executable as a controllable interpreter stand-in.
    let python = root.join(BASE).join("python");
    fs::create_dir_all(&python).unwrap();
    fs::copy(&signed, python.join("pythonw.exe")).unwrap();
    fs::write(root.join(COMMANDS[0]), "@exit /b 1\r\n").unwrap();
    let job = ProcessJob::new().unwrap();
    let err = handoff::probe(root, &job).await.unwrap_err();
    assert!(err.to_string().contains("exited before startup"), "{err:#}");
    assert!(staged.join(EXE).is_file());
    fs::write(root.join(COMMANDS[0]), concat!(
        "@echo off\r\n",
        "cd /d \"%SystemRoot%\"\r\n",
        "start \"\" /b \"%~dp0data\\apps\\ok-nte\\python\\pythonw.exe\" /d /c \"ping -n 3 127.0.0.1 >nul\"\r\n",
        "ping -n 5 127.0.0.1 >nul\r\n"
    )).unwrap();
    let err = handoff::probe(root, &job).await.unwrap_err();
    assert!(err.to_string().contains("Bundled Python exited"), "{err:#}");
    assert!(staged.join(EXE).is_file());
    job.wait_empty().await.unwrap();
    fs::write(
        root.join(COMMANDS[0]),
        concat!(
            "@echo off\r\n",
            "cd /d \"%SystemRoot%\"\r\n",
            "start \"\" /b \"%~dp0data\\apps\\ok-nte\\python\\pythonw.exe\" /d /c \"ping -n 25 127.0.0.1 >nul\"\r\n"
        ),
    )
    .unwrap();
    handoff::probe(root, &job).await.unwrap();
    assert!(!staged.join(EXE).exists());
    assert!(root.join(EXE).is_file());
    job.terminate().unwrap();
    job.wait_empty().await.unwrap();
}

#[cfg(windows)]
#[test]
fn invalid_signature_cannot_authorize_a_launcher() {
    let f = Fixture::new();
    let exe = f.0.join(EXE);
    fs::write(&exe, b"not a PE file").unwrap();
    assert!(handoff::verify_signer(&exe, &exe).is_err());
}

#[cfg(windows)]
#[test]
fn active_worker_blocks_recovery_until_it_exits() {
    use std::os::windows::fs::OpenOptionsExt;
    let f = Fixture::new();
    let task = f.0.join(TASK_DIR);
    fs::create_dir(&task).unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(task.join("handoff.lock"))
        .unwrap();
    assert!(tx::recover(&f.0).is_err());
    assert!(task.exists());
    drop(lock);
    assert!(!tx::recover(&f.0).unwrap());
    assert!(!task.exists());
}

impl Drop for Fixture {
    fn drop(&mut self) {
        use crate::extensions::file_operations::{remove_tree, DeletePolicy};
        remove_tree(
            &self.0,
            DeletePolicy::Disposable,
            "HTTP test cleanup",
            &|| false,
        )
        .unwrap();
    }
}

#[test]
fn route_only_unambiguous_full_archives() {
    let f = Fixture::new();
    let frozen = (
        "data/apps/ok-nte/working/pyappify-files.json",
        b"".as_slice(),
    );
    let http = (
        "ok-nte/data/apps/ok-nte/pyappify-package.json",
        b"".as_slice(),
    );
    assert_eq!(
        classify(&f.zip(&[frozen]), "ok-nte").unwrap(),
        Format::Frozen
    );
    assert_eq!(classify(&f.zip(&[http]), "ok-nte").unwrap(), Format::Http);
    for entries in [
        vec![http, frozen],
        vec![http, ("changes.json", b"")],
        vec![("unknown", b"")],
    ] {
        assert!(classify(&f.zip(&entries), "ok-nte").is_err());
    }
}

#[test]
fn upstream_default_channel_is_stable() {
    let f = Fixture::new();
    let path = f.package(|meta| {
        meta["update"]["sources"][0]
            .as_object_mut()
            .unwrap()
            .remove("channel");
    });
    let zip = ZipArchive::new(File::open(path).unwrap()).unwrap();
    extract(zip, &f.0, "v2.0.0").unwrap();
}

#[test]
fn reject_wrong_identity_source_and_corrupted_manifest() {
    for field in [
        "/app",
        "/platform",
        "/profile",
        "/version",
        "/update/sources/0/rid",
        "/update/sources/0/channel",
        "/files/working~1main.py/sha256",
    ] {
        let f = Fixture::new();
        let path = f.package(|meta| *meta.pointer_mut(field).unwrap() = "wrong".into());
        let zip = ZipArchive::new(File::open(path).unwrap()).unwrap();
        assert!(extract(zip, &f.0, "v2.0.0").is_err(), "{field}");
    }
}

#[test]
fn interrupted_handoff_restores_body_state_and_commands_without_losing_users() {
    let f = Fixture::new();
    let root = &f.0;
    let staged = root.join(TASK_DIR).join("staged");
    fs::create_dir_all(&staged).unwrap();
    let old = root.join(BASE).join("working");
    fs::create_dir_all(old.join("user_data")).unwrap();
    fs::write(old.join("user_data/preferences"), b"private").unwrap();
    fs::write(old.join("old.exe"), b"old").unwrap();
    fs::write(root.join(BASE).join("app.json"), b"old state").unwrap();
    fs::write(root.join(COMMANDS[0]), b"original").unwrap();
    let zip = ZipArchive::new(File::open(f.package(|_| {})).unwrap()).unwrap();
    let program = extract(zip, &staged, "v2.0.0").unwrap();
    let previous = ProgramFiles::new(["old.exe".into()]).unwrap();
    migrate_users(
        &old,
        &staged.join(BASE).join("working"),
        &previous,
        &program,
        || false,
    )
    .unwrap();
    let mut transaction = InstallTransaction::new(root, "ok-nte").unwrap();
    transaction.replace(BASE).unwrap();
    for cmd in COMMANDS {
        transaction.replace(cmd).unwrap();
    }
    transaction
        .apply_preparation("old state", || false)
        .unwrap();
    assert!(old.join("main.py").exists());
    assert!(!old.join("old.exe").exists());
    assert_eq!(
        fs::read(old.join("user_data/preferences")).unwrap(),
        b"private"
    );
    assert!(tx::recover(root).unwrap());
    assert!(!tx::recover(root).unwrap());
    assert!(old.join("old.exe").exists());
    assert!(!old.join("main.py").exists());
    assert_eq!(
        fs::read(old.join("user_data/preferences")).unwrap(),
        b"private"
    );
    assert_eq!(fs::read(root.join(COMMANDS[0])).unwrap(), b"original");
    assert!(!root.join(COMMANDS[1]).exists());
}
