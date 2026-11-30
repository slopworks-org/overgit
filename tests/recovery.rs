mod support;
#[cfg(test)]
mod tests {
    use crate::support::assert_file;
    use crate::support::row;
    use crate::support::{OutputExt as _, Sandbox};
    use serde_json::Value;
    use std::{
        collections::BTreeMap,
        fs,
        os::unix::fs::symlink,
        path::{Path, PathBuf},
        process::Stdio,
        time::{Duration, Instant},
    };
    impl Sandbox {
        fn backup(&self, name: &str, saved: &[u8], current: &[u8]) -> String {
            self.own_file(name, saved);
            self.write(name, current);
            self.run(&["add", "--force", name]);
            self.run("commit -m current");
            self.find(saved)
        }
        fn find(&self, bytes: &[u8]) -> String {
            fs::read_dir(self.root.join(".overgit/local/backups"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| fs::read(path.join("content")).ok().as_deref() == Some(bytes))
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        }
        fn entry(&self, id: &str) -> PathBuf {
            self.root.join(".overgit/local/backups").join(id)
        }
        fn count(&self) -> usize {
            fs::read_dir(self.root.join(".overgit/local/backups"))
                .unwrap()
                .count()
        }
    }
    fn files(directory: &Path) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(directory)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().to_str().unwrap().to_owned(),
                    fs::read(entry.path()).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn snapshot_preview_dryrun_restore_and_noop_preserve_source_and_indexes() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let saved = b"saved\0binary\x1b[31m\n";
        let id = sandbox.backup("f", saved, b"current\n");
        let source = files(&sandbox.entry(&id));
        let state = sandbox.metadata();
        let count = sandbox.count();
        let listing = sandbox.run("recovery list --porcelain").json();
        assert!(row(&listing["entries"], &serde_json::json!({"id": id})).is_some());
        let preview = sandbox.recovery("inspect", &id, "--porcelain", 0);
        assert!(!preview.stdout.contains(&27));
        assert!(preview.stdout.is_ascii());
        let report = preview.json();
        assert_eq!(report["saved"]["bytes"], saved.len());
        assert_eq!(report["restore"]["would_rescue_current"], true);
        sandbox.recovery("restore", &id, "--dry-run", 4);
        assert_eq!(sandbox.metadata(), state);
        assert_eq!(sandbox.count(), count);
        sandbox.assert_file("f", b"current\n");
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
        sandbox.recovery("restore", &id, "", 0);
        assert_eq!(sandbox.read("f"), saved);
        assert_eq!(sandbox.metadata(), state);
        assert_eq!(files(&sandbox.entry(&id)), source);
        assert_eq!(
            fs::read(sandbox.entry(&sandbox.find(b"current\n")).join("content")).unwrap(),
            b"current\n"
        );
        let count = sandbox.count();
        sandbox.recovery("restore", &id, "", 0);
        sandbox.recovery("restore", &id, "--dry-run", 0);
        assert_eq!(sandbox.count(), count);
    }

    #[test]
    fn metadata_requires_explicit_export_and_inspection_survives_pending_state() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own_file("one", b"one\n");
        let saved = sandbox.read(".overgit/manifest.json");
        sandbox.own_file("two", b"two\n");
        let id = sandbox.find(&saved);
        let state = sandbox.metadata();
        sandbox.recovery("restore", &id, "", 1);
        sandbox.recovery("restore", &id, "--to .overgit/manifest.json", 1);
        sandbox.recovery("restore", &id, "--to recovered.json", 0);
        assert_eq!(sandbox.read("recovered.json"), saved);
        assert_eq!(sandbox.metadata(), state);
        sandbox.write(".overgit/local/mutation.json", b"pending journal");
        sandbox.run("recovery list");
        sandbox.recovery("inspect", &id, "", 0);
        sandbox.recovery("restore", &id, "--to other.json --dry-run", 1);
        fs::remove_file(sandbox.root.join(".overgit/.git/index")).unwrap();
        sandbox.run("recovery list");
        sandbox.recovery("inspect", &id, "", 0);
    }

    #[test]
    fn directory_archive_leaf_and_symlink_restore_do_not_follow_source_links() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.commit_file("owned", b"saved owned\n", "owned");
        fs::remove_file(sandbox.root.join("owned")).unwrap();
        fs::create_dir(sandbox.root.join("owned")).unwrap();
        sandbox.write("owned/tool", b"#!/bin/sh\nexit 0\n");
        sandbox.chmod("owned/tool", 0o755);
        let outside = sandbox.temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret"), b"outside\n").unwrap();
        symlink(&outside, sandbox.root.join("owned/link")).unwrap();
        sandbox.run("apply --force");
        let entry = fs::read_dir(sandbox.root.join(".overgit/local/backups"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.join("content").is_dir())
            .unwrap();
        let id = entry.file_name().unwrap().to_str().unwrap();
        sandbox.recovery("inspect", id, "", 0);
        sandbox.recovery("restore", id, "", 1);
        sandbox.recovery("inspect", id, "--path link/secret", 1);
        let state = sandbox.metadata();
        sandbox.recovery("restore", id, "--path tool --to restored-tool", 0);
        assert_eq!(sandbox.mode("restored-tool") & 0o777, 0o755);
        sandbox.recovery("restore", id, "--path link --to restored-link", 0);
        assert_eq!(
            fs::read_link(sandbox.root.join("restored-link")).unwrap(),
            outside
        );
        assert_file(&outside, "secret", b"outside\n");
        assert_eq!(sandbox.metadata(), state);
        assert_file(&entry, "content/tool", b"#!/bin/sh\nexit 0\n");
    }

    #[test]
    fn damaged_sources_and_unsafe_destinations_fail_without_writes() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let id = sandbox.backup("f", b"saved\n", b"current\n");
        let state = sandbox.metadata();
        let count = sandbox.count();
        let outside = sandbox.temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("f"), b"outside\n").unwrap();
        symlink(&outside, sandbox.root.join("escape")).unwrap();
        for args in [
            vec!["recovery", "restore", &id, "--to", "escape/f"],
            vec!["recovery", "restore", &id, "--to", "../outside/f"],
            vec!["recovery", "inspect", "../backups"],
            vec!["recovery", "restore", &id, "--to", ".git/config"],
        ] {
            sandbox.cli(&args, 1);
        }
        fs::write(sandbox.entry(&id).join("content"), b"damaged payload\n").unwrap();
        sandbox.recovery("restore", &id, "--dry-run", 1);
        sandbox.recovery("restore", &id, "", 1);
        fs::remove_file(sandbox.entry(&id).join("content")).unwrap();
        symlink(outside.join("f"), sandbox.entry(&id).join("content")).unwrap();
        sandbox.recovery("inspect", &id, "", 1);
        assert_eq!(sandbox.metadata(), state);
        assert_eq!(sandbox.count(), count);
        sandbox.assert_file("f", b"current\n");
        assert_file(&outside, "f", b"outside\n");
    }

    #[test]
    fn interrupted_restore_retains_source_and_recovers_pre_restore_work() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let id = sandbox.backup("f", b"saved small\n", b"committed current\n");
        let source = files(&sandbox.entry(&id));
        let state = sandbox.metadata();
        let current = vec![b'x'; 32 * 1024 * 1024];
        fs::write(sandbox.root.join("f"), &current).unwrap();
        let mut child = sandbox
            .command(env!("CARGO_BIN_EXE_overgit"))
            .args(["recovery", "restore", &id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let journal = sandbox.root.join(".overgit/local/mutation.json");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !journal.exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "restore completed before interruption"
            );
            assert!(Instant::now() < deadline, "restore journal did not appear");
            std::thread::sleep(Duration::from_millis(1));
        }
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        assert!(journal.exists());
        assert_eq!(files(&sandbox.entry(&id)), source);
        sandbox.run("doctor --fix");
        assert!(!journal.exists());
        assert_eq!(sandbox.read("f"), current);
        assert_eq!(sandbox.metadata(), state);
        assert_eq!(files(&sandbox.entry(&id)), source);
    }
    #[test]
    fn real_aborted_pull_restores_selected_draft_without_resuming_session() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.backup("f", b"old overlay\n", b"shared overlay\n");
        let other = sandbox.temporary.path().join("other");
        sandbox.git(&[
            "clone",
            sandbox.root.to_str().unwrap(),
            other.to_str().unwrap(),
        ]);
        let other_cli = |args: &[&str]| {
            let output = sandbox
                .command(env!("CARGO_BIN_EXE_overgit"))
                .current_dir(&other)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                output.stderr_text()
            );
        };
        other_cli(&[
            "clone",
            sandbox.root.join(".overgit/.git").to_str().unwrap(),
        ]);
        sandbox.write("f", b"local divergence\n");
        sandbox.run("commit -m local");
        fs::write(other.join("f"), b"remote divergence\n").unwrap();
        other_cli(&["commit", "-m", "remote"]);
        sandbox.cli(
            &[
                "pull",
                "--no-rebase",
                other.join(".overgit/.git").to_str().unwrap(),
            ],
            3,
        );
        sandbox.write(".overgit/local/pull/tree/draft", b"isolated draft\n");
        sandbox.run("pull --abort");
        let entry = fs::read_dir(sandbox.root.join(".overgit/local/backups"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("pull-aborted-")
            })
            .unwrap();
        let id = entry.file_name().unwrap().to_str().unwrap();
        let before = sandbox.metadata();
        sandbox.recovery("inspect", id, "", 0);
        sandbox.recovery("restore", id, "--path draft --dry-run", 4);
        assert!(!sandbox.root.join("draft").exists());
        sandbox.recovery("restore", id, "--path draft", 0);
        sandbox.assert_file("draft", b"isolated draft\n");
        assert_file(&entry, "tree/draft", b"isolated draft\n");
        assert_eq!(sandbox.metadata(), before);
        assert!(!sandbox.root.join(".overgit/local/pull").exists());
    }
    #[test]
    fn invalid_missing_parent_destinations_fail_before_journaling() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let id = sandbox.backup("f", b"saved\n", b"current\n");
        let before = sandbox.metadata();
        let source = files(&sandbox.entry(&id));
        let count = sandbox.count();
        for destination in [
            format!("new-parent/{}", "x".repeat(300)),
            format!("new-parent/{}/leaf", "x".repeat(300)),
            format!("new-parent/{}", "界".repeat(300)),
            format!("new-parent/{}/leaf", vec!["x".repeat(100); 50].join("/")),
        ] {
            sandbox.recovery("restore", &id, &["--to", &destination, "--dry-run"], 1);
            sandbox.recovery("restore", &id, &["--to", &destination], 1);
            assert!(!sandbox.root.join("new-parent").exists());
            assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
            assert_eq!(sandbox.metadata(), before);
            assert_eq!(sandbox.count(), count);
            assert_eq!(files(&sandbox.entry(&id)), source);
            sandbox.run("doctor --fix");
        }
        // Use the actual filesystem's answer, not a UTF-8 byte-count assumption.
        for component in ["x".repeat(255), "é".repeat(200)] {
            match fs::symlink_metadata(sandbox.root.join(&component)) {
                Err(error) if error.kind() == std::io::ErrorKind::InvalidFilename => continue,
                Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
                Ok(_) => {}
            }
            let destination = format!("valid-parent/{component}");
            sandbox.recovery("restore", &id, &["--to", &destination, "--dry-run"], 4);
            sandbox.recovery("restore", &id, &["--to", &destination], 0);
            assert_eq!(sandbox.read(destination), b"saved\n");
        }
    }

    #[test]
    fn old_absent_invalid_target_journal_can_recover_without_discarding_existing_data() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let id = sandbox.backup("f", b"saved\n", b"current\n");
        let before = sandbox.metadata();
        let source = files(&sandbox.entry(&id));
        let snapshot =
            |bytes: &[u8]| serde_json::json!({"mode":"100644","data":STANDARD.encode(bytes)});
        let manifest = sandbox.read(".overgit/manifest.json");
        let index = sandbox.read(".overgit/.git/index");
        let exclude = sandbox.read(".git/info/exclude");
        let head = String::from_utf8(sandbox.overlay("rev-parse HEAD")).unwrap();
        let destination = format!("old-parent/{}", "x".repeat(300));
        let mut state = serde_json::json!({
            "version":1,"head":head.trim(),"index":snapshot(&index),"shared_indexes":{},
            "indexed":{"f":snapshot(b"current\n"),".overgit/manifest.json":snapshot(&manifest)},
            "manifest":snapshot(&manifest),"exclude":snapshot(&exclude),"detached":null,
            "work":{destination.clone():snapshot(b"must not discard original")},"flags":{destination.clone():null}
        });
        fs::create_dir(sandbox.root.join("old-parent")).unwrap();
        sandbox.write("old-parent/unrelated", b"retain directory content\n");
        let journal = sandbox.root.join(".overgit/local/mutation.json");
        fs::write(&journal, serde_json::to_vec(&state).unwrap()).unwrap();
        sandbox.cli("doctor --fix", 1);
        assert!(journal.exists());
        state["work"][&destination] = Value::Null;
        fs::write(&journal, serde_json::to_vec(&state).unwrap()).unwrap();
        sandbox.run("doctor --fix");
        assert!(!journal.exists());
        assert_eq!(sandbox.metadata(), before);
        assert_eq!(files(&sandbox.entry(&id)), source);
        sandbox.assert_file("old-parent/unrelated", b"retain directory content\n");
    }
}
