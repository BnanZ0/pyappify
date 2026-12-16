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
fn pending_handoff() -> Fixture {
    let f = Fixture::new();
    let root = &f.0;
    let staged = root.join(TASK_DIR).join("staged");
    fs::create_dir_all(root.join(BASE)).unwrap();
    fs::create_dir_all(staged.join(BASE)).unwrap();
    fs::write(root.join(BASE).join("app.json"), b"frozen").unwrap();
    fs::write(staged.join(BASE).join("app.json"), b"http").unwrap();
    let mut transaction = InstallTransaction::new(root, "ok-nte").unwrap();
    transaction.replace(BASE).unwrap();
    transaction.apply_preparation("frozen", || false).unwrap();
    f
}

#[cfg(windows)]
#[test]
fn direct_launch_commits_even_when_the_new_program_exits_with_error() {
    let f = pending_handoff();
    let root = &f.0;
    // Signed system executable which exits with a usage error without arguments.
    // No CMD file, Python interpreter or application handshake is present.
    let signed = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/where.exe");
    fs::copy(&signed, root.join(EXE)).unwrap();
    fs::copy(&signed, root.join(TASK_DIR).join("staged").join(EXE)).unwrap();
    let mut child = handoff::execute(root, b"commit".as_slice()).unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(root.join(EXE).is_file());
    assert!(!root.join(TASK_DIR).exists());
    assert!(!tx::recover(root).unwrap());
    assert_eq!(fs::read(root.join(BASE).join("app.json")).unwrap(), b"http");
}

#[cfg(windows)]
#[test]
fn invalid_signature_rolls_back_before_launcher_replacement() {
    let f = pending_handoff();
    let root = &f.0;
    fs::write(root.join(EXE), b"old launcher").unwrap();
    fs::write(
        root.join(TASK_DIR).join("staged").join(EXE),
        b"not a PE file",
    )
    .unwrap();
    let err = handoff::execute(root, b"commit".as_slice()).unwrap_err();
    assert!(err.to_string().contains("signature"), "{err:#}");
    assert_eq!(fs::read(root.join(EXE)).unwrap(), b"old launcher");
    assert_eq!(
        fs::read(root.join(BASE).join("app.json")).unwrap(),
        b"frozen"
    );
    assert!(!root.join(TASK_DIR).exists());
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
