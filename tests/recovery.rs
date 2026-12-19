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
        assert_eq!(report["restore"]["would_rescue_current"], false);
        sandbox.recovery("restore", &id, "--dry-run", 4);
        assert_eq!(sandbox.metadata(), state);
        assert_eq!(sandbox.count(), count);
        sandbox.assert_file("f", b"current\n");
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
        sandbox.recovery("restore", &id, "", 0);
        assert_eq!(sandbox.read("f"), saved);
        assert_eq!(sandbox.metadata(), state);
        assert_eq!(files(&sandbox.entry(&id)), source);
        assert_eq!(sandbox.count(), count);
        sandbox.write("f", b"uncommitted current\n");
        let preview = sandbox.recovery("inspect", &id, "--porcelain", 0).json();
        assert_eq!(preview["restore"]["would_rescue_current"], true);
        sandbox.recovery("restore", &id, "--dry-run", 4);
        assert_eq!(sandbox.count(), count);
        sandbox.recovery("restore", &id, "", 0);
        assert_eq!(sandbox.read("f"), saved);
        assert_eq!(
            fs::read(
                sandbox
                    .entry(&sandbox.find(b"uncommitted current\n"))
                    .join("content")
            )
            .unwrap(),
            b"uncommitted current\n"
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
        fs::remove_file(sandbox.root.join(".overgit/gitdir/index")).unwrap();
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
        sandbox.run("attach --force");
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
            sandbox.root.join(".overgit/gitdir").to_str().unwrap(),
        ]);
        sandbox.write("f", b"local divergence\n");
        sandbox.run("commit -m local");
        fs::write(other.join("f"), b"remote divergence\n").unwrap();
        other_cli(&["commit", "-m", "remote"]);
        sandbox.cli(
            &[
                "pull",
                "--no-rebase",
                other.join(".overgit/gitdir").to_str().unwrap(),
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
        let index = sandbox.read(".overgit/gitdir/index");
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

    fn set_recovery_timestamp(entry: &Path, timestamp: u64) {
        let path = entry.join("recovery.json");
        let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        meta["timestamp_unix"] = serde_json::json!(timestamp);
        fs::write(path, serde_json::to_vec_pretty(&meta).unwrap()).unwrap();
    }

    fn set_session_timestamp(entry: &Path, timestamp: u64) {
        let path = entry.join("session.json");
        let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        meta["started_at_unix"] = serde_json::json!(timestamp);
        fs::write(path, serde_json::to_vec_pretty(&meta).unwrap()).unwrap();
    }

    #[test]
    fn clean_committed_operations_create_no_backups() {
        // 1. Clean base-HEAD and overlay-HEAD rm / restore operations create zero backups.
        let sandbox = Sandbox::new(&[
            ("dir/a", b"a\n"),
            ("dir/b", b"b\n"),
            ("dir/sub/c", b"c\n"),
            ("notes/SPEC.md", b"spec\n"),
            ("single", b"single\n"),
            ("owned_clean", b"base owned\n"),
            ("clean_merge", b"a\nb\nc\nd\n"),
            ("conflict", b"base fork\n"),
        ])
        .initialized();
        sandbox.commit_file("owned_clean", b"committed override\n", "override");
        sandbox.commit_file("addition_clean", b"committed addition\n", "addition");
        sandbox.run("rm dir");
        sandbox.run("commit -m 'rm dir'");
        sandbox.run("rm --pattern SPEC.md");
        sandbox.run("commit -m 'rm pattern'");
        sandbox.run("rm single");
        sandbox.run("commit -m 'rm single'");
        sandbox.run("rm owned_clean");
        sandbox.run("commit -m 'rm owned'");
        sandbox.run("rm addition_clean");
        sandbox.run("commit -m 'rm addition'");
        sandbox.run("restore dir");
        sandbox.run("commit -m 'restore dir'");
        sandbox.run("restore --pattern SPEC.md");
        sandbox.run("commit -m 'restore pattern'");
        sandbox.run("restore --all");
        sandbox.run("commit -m 'restore all'");
        assert!(!sandbox.root.join(".overgit/local/backups").exists());

        // 2. Clean 3-way sync and binary/deletion conflict resolution on committed files create zero backups.
        sandbox.commit_file("clean_merge", b"ours\nb\nc\nd\n", "ours merge");
        sandbox.upstream(&[("clean_merge", Some(b"a\nb\nc\ntheirs\n"))]);
        sandbox.run("sync");
        sandbox.run("commit -m 'synced clean merge'");
        assert!(!sandbox.root.join(".overgit/local/backups").exists());

        sandbox.commit_file("conflict", b"\x00ours\x01\n", "ours binary");
        sandbox.upstream(&[("conflict", Some(b"\x00theirs\x02\n"))]);
        sandbox.cli("sync", 3);
        sandbox.run("resolve --keep conflict");
        sandbox.run("commit -m 'resolved keep'");
        assert!(!sandbox.root.join(".overgit/local/backups").exists());

        sandbox.upstream(&[("conflict", Some(b"\x00theirs two\x03\n"))]);
        sandbox.cli("sync", 3);
        sandbox.run("resolve --take-upstream conflict");
        sandbox.run("commit -m 'resolved upstream'");
        assert!(!sandbox.root.join(".overgit/local/backups").exists());

        // 3. Pull releasing dropped committed paths creates zero backups.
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
            sandbox.root.join(".overgit/gitdir").to_str().unwrap(),
        ]);
        sandbox.commit_file("released", b"committed on main\n", "add released");
        other_cli(&[
            "pull",
            sandbox.root.join(".overgit/gitdir").to_str().unwrap(),
        ]);
        other_cli(&["rm", "released"]);
        other_cli(&["commit", "-m", "drop released"]);
        sandbox.run(&["pull", other.join(".overgit/gitdir").to_str().unwrap()]);
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
    }

    fn backups_for_path(root: &Path, target: &str) -> Vec<Vec<u8>> {
        fs::read_dir(root.join(".overgit/local/backups"))
            .unwrap()
            .filter_map(|entry| {
                let path = entry.unwrap().path();
                (fs::read(path.join("path")).ok().as_deref() == Some(target.as_bytes()))
                    .then(|| fs::read(path.join("content")).unwrap())
            })
            .collect()
    }

    #[test]
    fn uncommitted_mode_and_staged_content_are_rescued_once() {
        // 1. Staged-only addition removed with --force creates exactly one backup for the file.
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own_file("staged_only", b"staged only bytes\n");
        sandbox.run("rm --force staged_only");
        assert_eq!(
            backups_for_path(&sandbox.root, "staged_only"),
            vec![b"staged only bytes\n".to_vec()]
        );

        // 2. Staged-only addition with a different uncommitted edit creates two distinct backups.
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own_file("both", b"staged v1\n");
        sandbox.write("both", b"working v2\n");
        sandbox.run("rm --force both");
        let both_backups = backups_for_path(&sandbox.root, "both");
        assert_eq!(both_backups.len(), 2);
        assert!(both_backups.contains(&b"staged v1\n".to_vec()));
        assert!(both_backups.contains(&b"working v2\n".to_vec()));

        // 3. Mode-only uncommitted edit is rescued on rm --force and recovery restore.
        let sandbox = Sandbox::new(&[("script", b"#!/bin/sh\n")]).initialized();
        sandbox.commit_file("script", b"#!/bin/sh\n", "commit 644");
        let old_id = {
            sandbox.own_file("other", b"old\n");
            sandbox.write("other", b"new\n");
            sandbox.run("add --force other");
            sandbox.run("commit -m other");
            sandbox.find(b"old\n")
        };
        let before_count = sandbox.count();
        sandbox.chmod("script", 0o755);
        sandbox.run("rm --force script");
        assert_eq!(sandbox.count(), before_count + 1);
        let mode_backup = sandbox
            .entry(&sandbox.find(b"#!/bin/sh\n"))
            .join("recovery.json");
        let meta: Value = serde_json::from_slice(&fs::read(mode_backup).unwrap()).unwrap();
        assert_eq!(meta["original_mode"], "100755");
        sandbox.commit_file("mode_target", b"same bytes\n", "commit target");
        sandbox.chmod("mode_target", 0o755);
        let preview = sandbox
            .recovery(
                "restore",
                &old_id,
                "--to mode_target --dry-run --porcelain",
                4,
            )
            .json();
        assert_eq!(preview["restore"]["would_rescue_current"], true);
    }

    #[test]
    fn unborn_head_content_is_rescued() {
        // 1. Unborn overlay HEAD does not treat staged-only files as committed.
        let unborn_overlay = Sandbox::new(&[("base_f", b"base\n")]).initialized();
        unborn_overlay.overlay("update-ref -d refs/heads/main");
        assert!(
            !unborn_overlay
                .output(&["git", "rev-parse", "--verify", "HEAD"])
                .status
                .success()
        );
        unborn_overlay.own_file("unborn_staged", b"unborn overlay bytes\n");
        unborn_overlay.run("rm --force unborn_staged");
        assert_eq!(
            backups_for_path(&unborn_overlay.root, "unborn_staged"),
            vec![b"unborn overlay bytes\n".to_vec()]
        );

        // 2. Unborn base HEAD does not treat staged base files as committed.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        crate::support::git_ok(root, "init -b main");
        crate::support::git_ok(root, "config user.name Test");
        crate::support::git_ok(root, "config user.email test@example.com");
        fs::write(root.join("staged_base"), b"unborn base bytes\n").unwrap();
        crate::support::git_ok(root, "add staged_base");
        crate::support::cli(root, "init").assert_success();
        fs::write(root.join("note"), b"v1\n").unwrap();
        crate::support::cli(root, "add note").assert_success();
        fs::write(root.join("note"), b"v2\n").unwrap();
        crate::support::cli(root, "add --force note").assert_success();
        let backups = root.join(".overgit/local/backups");
        let id = fs::read_dir(&backups)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name()
            .to_str()
            .unwrap()
            .to_owned();
        let before = fs::read_dir(&backups).unwrap().count();
        crate::support::cli(root, &["recovery", "restore", &id, "--to", "staged_base"])
            .assert_success();
        assert_eq!(fs::read_dir(&backups).unwrap().count(), before + 1);
    }

    #[test]
    fn new_backup_format_verifies_checksum_and_reads_legacy_entries() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let payload = b"new format payload\0\x01\n";
        let id = sandbox.backup("f", payload, b"current\n");
        let entry = sandbox.entry(&id);

        // New format omits snapshot.json and records content_bytes + lowercase content_sha256.
        assert!(!entry.join("snapshot.json").exists());
        let meta: Value =
            serde_json::from_slice(&fs::read(entry.join("recovery.json")).unwrap()).unwrap();
        assert_eq!(meta["content_bytes"], payload.len());
        let digest = meta["content_sha256"].as_str().unwrap();
        assert_eq!(digest.len(), 64);
        assert!(digest.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));

        // Legacy entry without content_bytes/content_sha256 and with snapshot.json works too.
        let legacy_id = "legacy-snapshot";
        let legacy_dir = sandbox.entry(legacy_id);
        fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_bytes = b"legacy bytes\n";
        fs::write(legacy_dir.join("path"), b"f").unwrap();
        fs::write(legacy_dir.join("content"), legacy_bytes).unwrap();
        fs::write(
            legacy_dir.join("snapshot.json"),
            serde_json::to_vec(&serde_json::json!({
                "mode": "100644",
                "data": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, legacy_bytes),
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            legacy_dir.join("recovery.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "timestamp_unix": 1_700_000_000u64,
                "original_path": "f",
                "reason": "replaced local content",
                "original_type": "file",
                "original_mode": "100644",
                "content_location": "content",
            }))
            .unwrap(),
        )
        .unwrap();
        let listing = sandbox.run("recovery list --porcelain").json();
        assert_eq!(
            row(&listing["entries"], &serde_json::json!({"id": legacy_id})).unwrap()["format"],
            "snapshot"
        );
        sandbox.recovery("inspect", legacy_id, "--porcelain", 0);
        sandbox.recovery("restore", legacy_id, "--to legacy-out", 0);
        sandbox.assert_file("legacy-out", legacy_bytes);

        // Tampering content of new entry (same byte length, different content) fails SHA-256 check.
        let mut tampered = payload.to_vec();
        tampered[0] ^= 0xff;
        fs::write(entry.join("content"), &tampered).unwrap();
        sandbox.recovery("inspect", &id, "", 1);
        sandbox.recovery("restore", &id, "--to should-not-exist", 1);
        assert!(!sandbox.root.join("should-not-exist").exists());
    }

    fn seed_prune_entries(sandbox: &Sandbox) -> [String; 6] {
        let id_old_a = sandbox.backup("f1", b"snap-old-a\n", b"c1\n");
        let id_old_b = sandbox.backup("f2", b"snap-old-b\n", b"c2\n");
        let id_mid = sandbox.backup("f3", b"snap-mid\n", b"c3\n");
        let id_new = sandbox.backup("f4", b"snap-new\n", b"c4\n");

        sandbox.commit_file("dir_target", b"owned\n", "own dir target");
        fs::remove_file(sandbox.root.join("dir_target")).unwrap();
        fs::create_dir(sandbox.root.join("dir_target")).unwrap();
        sandbox.write("dir_target/inner", b"inner\n");
        sandbox.run("attach --force");
        let dir_id = fs::read_dir(sandbox.root.join(".overgit/local/backups"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.join("content").is_dir())
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();

        let other = sandbox.temporary.path().join("other");
        sandbox.git(&[
            "clone",
            sandbox.root.to_str().unwrap(),
            other.to_str().unwrap(),
        ]);
        let other_cli = |args: &[&str]| {
            sandbox
                .command(env!("CARGO_BIN_EXE_overgit"))
                .current_dir(&other)
                .args(args)
                .output()
                .unwrap()
                .assert_success();
        };
        other_cli(&[
            "clone",
            sandbox.root.join(".overgit/gitdir").to_str().unwrap(),
        ]);
        sandbox.write("f1", b"local pull\n");
        sandbox.run("commit -m local-pull");
        fs::write(other.join("f1"), b"remote pull\n").unwrap();
        other_cli(&["commit", "-m", "remote-pull"]);
        sandbox.cli(
            &[
                "pull",
                "--no-rebase",
                other.join(".overgit/gitdir").to_str().unwrap(),
            ],
            3,
        );
        sandbox.run("pull --abort");
        let pull_id = fs::read_dir(sandbox.root.join(".overgit/local/backups"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("pull-aborted-")
            })
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        set_recovery_timestamp(&sandbox.entry(&id_old_a), now - 20 * 86_400);
        set_recovery_timestamp(&sandbox.entry(&id_old_b), now - 10 * 86_400);
        set_recovery_timestamp(&sandbox.entry(&id_mid), now - 2 * 86_400);
        set_recovery_timestamp(&sandbox.entry(&id_new), now - 60);
        set_recovery_timestamp(&sandbox.entry(&dir_id), now - 30);
        set_session_timestamp(&sandbox.entry(&pull_id), now - 15);
        [id_old_a, id_old_b, id_mid, id_new, dir_id, pull_id]
    }

    #[test]
    fn recovery_prune_selectors_and_porcelain() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let [id_old_a, id_old_b, id_mid, id_new, dir_id, pull_id] = seed_prune_entries(&sandbox);

        // --id dry-run exits 4, deduplicates repeated IDs, and leaves entry on disk.
        let dry = sandbox
            .cli(
                &[
                    "recovery",
                    "prune",
                    "--id",
                    &id_old_a,
                    "--id",
                    &id_old_a,
                    "--dry-run",
                    "--porcelain",
                ],
                4,
            )
            .json();
        assert_eq!(dry["version"], 1);
        assert_eq!(dry["location"], ".overgit/local/backups");
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["result"], "would-prune");
        assert_eq!(dry["deleted"].as_array().unwrap().len(), 1);
        assert_eq!(dry["deleted"][0]["id"], id_old_a);
        assert_eq!(dry["deleted"][0]["format"], "snapshot");
        assert_eq!(dry["kept_count"], 5);
        assert_eq!(dry["skipped"].as_array().unwrap().len(), 0);
        assert!(dry["reclaimed_bytes"].as_u64().unwrap() > 0);
        assert!(sandbox.entry(&id_old_a).exists());

        // Combined --older-than 5d --keep-last 5 deletes only id_old_a (20d old, 6th newest).
        let combined = sandbox
            .cli(
                &[
                    "recovery",
                    "prune",
                    "--older-than",
                    "5d",
                    "--keep-last",
                    "5",
                    "--porcelain",
                ],
                0,
            )
            .json();
        assert_eq!(combined["result"], "pruned");
        assert_eq!(combined["deleted"][0]["id"], id_old_a);
        assert_eq!(combined["kept_count"], 5);
        assert!(!sandbox.entry(&id_old_a).exists());

        // --older-than 1w deletes id_old_b (10d > 7d).
        let older = sandbox
            .cli(
                &["recovery", "prune", "--older-than", "1w", "--porcelain"],
                0,
            )
            .json();
        assert_eq!(older["deleted"][0]["id"], id_old_b);
        assert_eq!(older["kept_count"], 4);

        // --keep-last 3 deletes id_mid (4th newest) and keeps id_new, dir_id, pull_id.
        let keep_three = sandbox
            .cli(&["recovery", "prune", "--keep-last", "3", "--porcelain"], 0)
            .json();
        assert_eq!(keep_three["deleted"][0]["id"], id_mid);
        assert_eq!(keep_three["kept_count"], 3);

        // No matching entries with --dry-run exits 0 and reports "unchanged".
        let noop_dry = sandbox
            .cli(
                &[
                    "recovery",
                    "prune",
                    "--older-than",
                    "30d",
                    "--dry-run",
                    "--porcelain",
                ],
                0,
            )
            .json();
        assert_eq!(noop_dry["result"], "unchanged");
        assert_eq!(noop_dry["reclaimed_bytes"], 0);
        let noop_human = sandbox.cli(&["recovery", "prune", "--older-than", "30d"], 0);
        assert!(
            noop_human
                .stdout_text()
                .contains("no matching local recovery entries")
        );
        assert!(sandbox.entry(&id_new).exists());
        assert!(sandbox.entry(&dir_id).exists());
        assert!(sandbox.entry(&pull_id).exists());
    }

    #[test]
    fn recovery_prune_safety_and_pending_guards() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.cli(&["recovery", "prune"], 2);
        for bad in ["", "10", "10x", "+1d", "99999999999999999999w"] {
            sandbox.cli(&["recovery", "prune", "--older-than", bad], 1);
        }
        sandbox.cli(&["recovery", "prune", "--older-than=-1d"], 1);

        let [id_old_a, _, _, id_new, dir_id, pull_id] = seed_prune_entries(&sandbox);
        let outside = sandbox.temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"must survive\n").unwrap();
        let backups = sandbox.root.join(".overgit/local/backups");
        symlink(&outside, backups.join("symlink-entry")).unwrap();
        fs::write(backups.join("plain-file"), b"opaque").unwrap();
        fs::create_dir(backups.join("incomplete-dir")).unwrap();

        // --id validates all IDs up front; missing ID aborts without deleting anything.
        sandbox.cli(
            &["recovery", "prune", "--id", &id_old_a, "--id", "missing-id"],
            1,
        );
        assert!(sandbox.entry(&id_old_a).exists());

        // Refuse during pending mutation, sync, or pull.
        sandbox.write(".overgit/local/mutation.json", b"{}");
        sandbox.cli(&["recovery", "prune", "--all"], 1);
        fs::remove_file(sandbox.root.join(".overgit/local/mutation.json")).unwrap();
        sandbox.write(".overgit/local/sync.json", b"{}");
        sandbox.cli(&["recovery", "prune", "--all"], 1);
        fs::remove_file(sandbox.root.join(".overgit/local/sync.json")).unwrap();
        fs::create_dir_all(sandbox.root.join(".overgit/local/pull")).unwrap();
        sandbox.write(".overgit/local/pull/session.json", b"{}");
        sandbox.cli(&["recovery", "prune", "--all"], 1);
        fs::remove_dir_all(sandbox.root.join(".overgit/local/pull")).unwrap();

        // --all deletes all recognized entries while skipping unsafe/corrupt ones.
        let pruned_all = sandbox
            .cli(&["recovery", "prune", "--all", "--porcelain"], 0)
            .json();
        assert_eq!(pruned_all["result"], "pruned");
        assert_eq!(pruned_all["deleted"].as_array().unwrap().len(), 6);
        assert_eq!(pruned_all["kept_count"], 0);
        assert_eq!(pruned_all["skipped"].as_array().unwrap().len(), 3);
        assert!(!sandbox.entry(&id_new).exists());
        assert!(!sandbox.entry(&dir_id).exists());
        assert!(!sandbox.entry(&pull_id).exists());
        assert!(backups.join("symlink-entry").is_symlink());
        assert!(backups.join("plain-file").is_file());
        assert!(backups.join("incomplete-dir").is_dir());
        assert_file(&outside, "keep", b"must survive\n");

        // Removing the skipped entries clears status recovery-entries.
        fs::remove_file(backups.join("symlink-entry")).unwrap();
        fs::remove_file(backups.join("plain-file")).unwrap();
        fs::remove_dir(backups.join("incomplete-dir")).unwrap();
        let status = sandbox.run("status --porcelain").json();
        assert!(
            row(
                &status["problems"],
                &serde_json::json!({"code": "recovery-entries"})
            )
            .is_none()
        );
    }

    #[test]
    fn snapshot_integrity_metadata_and_marker_types_are_strictly_validated() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();

        let write_snapshot_entry = |id: &str, meta: Value, content: &[u8]| {
            let dir = sandbox.entry(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("path"), b"f").unwrap();
            fs::write(dir.join("content"), content).unwrap();
            fs::write(
                dir.join("recovery.json"),
                serde_json::to_vec_pretty(&meta).unwrap(),
            )
            .unwrap();
        };

        let missing_both = "missing-both";
        write_snapshot_entry(
            missing_both,
            serde_json::json!({
                "timestamp_unix": 1_700_000_000u64,
                "original_path": "f",
                "reason": "replaced local content",
                "original_type": "file",
                "original_mode": "100644",
                "content_location": "content",
            }),
            b"payload\n",
        );

        let missing_sha = "missing-sha";
        write_snapshot_entry(
            missing_sha,
            serde_json::json!({
                "timestamp_unix": 1_700_000_000u64,
                "original_path": "f",
                "reason": "replaced local content",
                "original_type": "file",
                "original_mode": "100644",
                "content_location": "content",
                "content_bytes": 8,
            }),
            b"payload\n",
        );

        let missing_bytes = "missing-bytes";
        write_snapshot_entry(
            missing_bytes,
            serde_json::json!({
                "timestamp_unix": 1_700_000_000u64,
                "original_path": "f",
                "reason": "replaced local content",
                "original_type": "file",
                "original_mode": "100644",
                "content_location": "content",
                "content_sha256": "0".repeat(64),
            }),
            b"payload\n",
        );

        let dir_marker = "dir-snapshot-marker";
        let valid_id = sandbox.backup("f", b"valid payload\n", b"current\n");
        let valid_dir = sandbox.entry(&valid_id);
        let copy_dir = sandbox.entry(dir_marker);
        fs::create_dir_all(&copy_dir).unwrap();
        for name in ["path", "content", "recovery.json"] {
            fs::copy(valid_dir.join(name), copy_dir.join(name)).unwrap();
        }
        fs::create_dir(copy_dir.join("snapshot.json")).unwrap();

        for bad in [missing_both, missing_sha, missing_bytes, dir_marker] {
            sandbox.recovery("inspect", bad, "", 1);
            sandbox.recovery("restore", bad, "--to out", 1);
            assert!(!sandbox.root.join("out").exists());
        }

        let listing = sandbox.run("recovery list --porcelain").json();
        assert_eq!(
            row(&listing["entries"], &serde_json::json!({"id": dir_marker})).unwrap()["format"],
            "unsupported"
        );

        let pruned = sandbox
            .cli(&["recovery", "prune", "--all", "--porcelain"], 0)
            .json();
        assert_eq!(pruned["deleted"].as_array().unwrap().len(), 1);
        assert_eq!(pruned["deleted"][0]["id"], valid_id);
        assert_eq!(pruned["skipped"].as_array().unwrap().len(), 4);
        for bad in [missing_both, missing_sha, missing_bytes, dir_marker] {
            assert!(sandbox.entry(bad).exists());
            assert!(row(&pruned["skipped"], &serde_json::json!({"id": bad})).is_some());
        }
    }

    #[test]
    fn recovery_prune_id_requires_exact_case_and_rejects_mixed_invalid_ids() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let valid_id = sandbox.backup("f", b"saved\n", b"current\n");
        let wrong_case = valid_id.to_ascii_uppercase();
        assert_ne!(wrong_case, valid_id);

        sandbox.cli(&["recovery", "prune", "--id", &wrong_case], 1);
        assert!(sandbox.entry(&valid_id).exists());

        let outside = sandbox.temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let backups = sandbox.root.join(".overgit/local/backups");
        symlink(&outside, backups.join("symlink-entry")).unwrap();
        fs::create_dir(backups.join("corrupt-entry")).unwrap();

        sandbox.cli(
            &[
                "recovery",
                "prune",
                "--id",
                &valid_id,
                "--id",
                "symlink-entry",
            ],
            1,
        );
        assert!(sandbox.entry(&valid_id).exists());

        sandbox.cli(
            &[
                "recovery",
                "prune",
                "--id",
                &valid_id,
                "--id",
                "corrupt-entry",
            ],
            1,
        );
        assert!(sandbox.entry(&valid_id).exists());
    }

    #[test]
    fn recovery_prune_skips_pull_archive_with_unsupported_session_version() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let id = "pull-aborted-unsupported";
        let dir = sandbox.entry(id);
        fs::create_dir_all(dir.join("tree")).unwrap();
        fs::write(
            dir.join("session.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 2,
                "started_at_unix": 1_700_000_000u64,
                "head": "0000000000000000000000000000000000000000",
                "branch": null,
                "refs": {},
                "manifest": [],
                "index": [],
                "base_head": null,
                "base_index": null,
                "work": {},
            }))
            .unwrap(),
        )
        .unwrap();

        let pruned = sandbox
            .cli(&["recovery", "prune", "--all", "--porcelain"], 0)
            .json();
        assert_eq!(pruned["result"], "unchanged");
        assert!(pruned["deleted"].as_array().unwrap().is_empty());
        assert_eq!(pruned["skipped"].as_array().unwrap().len(), 1);
        assert_eq!(pruned["skipped"][0]["id"], id);
        assert!(
            pruned["skipped"][0]["error"]
                .as_str()
                .unwrap()
                .contains("unsupported archived pull version")
        );
        assert!(dir.exists());
    }

    #[test]
    fn recovery_prune_rejects_and_skips_incomplete_pull_archive_session() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let id = "pull-aborted-incomplete";
        let dir = sandbox.entry(id);
        fs::create_dir_all(dir.join("tree")).unwrap();
        let draft_bytes = b"draft payload\n";
        fs::write(dir.join("tree/draft"), draft_bytes).unwrap();
        fs::write(
            dir.join("session.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "started_at_unix": 1u64,
            }))
            .unwrap(),
        )
        .unwrap();

        sandbox.cli(&["recovery", "prune", "--id", id], 1);
        assert!(dir.exists());
        assert_eq!(fs::read(dir.join("tree/draft")).unwrap(), draft_bytes);

        let pruned = sandbox
            .cli(&["recovery", "prune", "--all", "--porcelain"], 0)
            .json();
        assert_eq!(pruned["result"], "unchanged");
        assert!(pruned["deleted"].as_array().unwrap().is_empty());
        assert_eq!(pruned["skipped"].as_array().unwrap().len(), 1);
        assert_eq!(pruned["skipped"][0]["id"], id);
        assert!(dir.exists());
        assert_eq!(fs::read(dir.join("tree/draft")).unwrap(), draft_bytes);
    }

    #[test]
    fn recovery_prune_validates_snapshot_payloads_and_legacy_json() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();

        // 1. New-format snapshot with tampered content (SHA-256 / byte length mismatch) is skipped.
        let tampered_id = sandbox.backup("f", b"original payload\n", b"current\n");
        let tampered_content = sandbox.entry(&tampered_id).join("content");
        let tampered_bytes = b"tampered!\n";
        fs::write(&tampered_content, tampered_bytes).unwrap();

        // 2. Legacy snapshot with malformed snapshot.json is skipped.
        let legacy_id = "legacy-malformed-json";
        let legacy_dir = sandbox.entry(legacy_id);
        fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_bytes = b"legacy content bytes\n";
        fs::write(legacy_dir.join("path"), b"f").unwrap();
        fs::write(legacy_dir.join("content"), legacy_bytes).unwrap();
        fs::write(legacy_dir.join("snapshot.json"), b"{not valid json").unwrap();
        fs::write(
            legacy_dir.join("recovery.json"),
            serde_json::to_vec(&serde_json::json!({
                "timestamp_unix": 1_700_000_000u64,
                "original_path": "f",
                "reason": "replaced local content",
                "original_type": "file",
                "original_mode": "100644",
                "content_location": "content",
            }))
            .unwrap(),
        )
        .unwrap();

        for bad in [&tampered_id, legacy_id] {
            sandbox.cli(&["recovery", "prune", "--id", bad], 1);
        }

        let pruned = sandbox
            .cli(&["recovery", "prune", "--all", "--porcelain"], 0)
            .json();
        assert_eq!(pruned["result"], "unchanged");
        assert!(pruned["deleted"].as_array().unwrap().is_empty());
        assert_eq!(pruned["skipped"].as_array().unwrap().len(), 2);
        assert!(row(&pruned["skipped"], &serde_json::json!({"id": tampered_id})).is_some());
        assert!(row(&pruned["skipped"], &serde_json::json!({"id": legacy_id})).is_some());
        assert_eq!(fs::read(&tampered_content).unwrap(), tampered_bytes);
        assert_eq!(fs::read(legacy_dir.join("content")).unwrap(), legacy_bytes);
    }

    #[test]
    fn history_rewriting_pull_rescues_displaced_files_while_fast_forward_does_not() {
        let sandbox = Sandbox::new(&[
            ("base", b"base\n"),
            ("ff_whiteout", b"ff base\n"),
            ("whiteout_base", b"base whiteout\n"),
        ]);
        let remote = sandbox.init_remote();
        sandbox.own_file("ff_dropped", b"ff bytes\n");
        sandbox.own_file("ff_rewritten", b"ff v1\n");
        sandbox.own_file("ff_whiteout", b"ff override\n");
        sandbox.run("commit -m 'seed ff files'");
        sandbox.run("push -u origin main");
        let other = sandbox.clone_overlay(&remote);

        // Normal fast-forward pull dropping, rewriting, and whiteout-deleting owned files creates zero backups.
        sandbox.run("rm ff_dropped");
        sandbox.own_file("ff_rewritten", b"ff v2\n");
        sandbox.run("rm ff_whiteout");
        sandbox.run("commit -m 'ff changes'");
        sandbox.run("push");
        crate::support::cli_code(&other, "pull --ff-only", 0);
        assert!(!other.join("ff_dropped").exists());
        crate::support::assert_file(&other, "ff_rewritten", b"ff v2\n");
        assert!(!other.join("ff_whiteout").exists());
        assert!(!other.join(".overgit/local/backups").exists());

        // Upstream adds/overrides owned files, downstream pulls them, then upstream rewrites history
        // releasing one, rewriting one in place, and turning one into a whiteout.
        let before_rewrite = String::from_utf8(sandbox.overlay("rev-parse HEAD")).unwrap();
        sandbox.own_file("displaced", b"displaced bytes\n");
        sandbox.own_file("rewritten", b"rewritten v1\n");
        sandbox.own_file("whiteout_base", b"override v1\n");
        sandbox.run("commit -m 'add displaced files'");
        sandbox.run("push");
        crate::support::cli_code(&other, "pull --ff-only", 0);
        crate::support::assert_file(&other, "displaced", b"displaced bytes\n");
        crate::support::assert_file(&other, "rewritten", b"rewritten v1\n");
        crate::support::assert_file(&other, "whiteout_base", b"override v1\n");
        assert!(!other.join(".overgit/local/backups").exists());

        sandbox.overlay(&["reset", "--hard", before_rewrite.trim()]);
        sandbox.git(&["update-index", "--no-skip-worktree", "whiteout_base"]);
        sandbox.run("attach --force");
        sandbox.write("whiteout_base", b"base whiteout\n");
        sandbox.own_file("rewritten", b"rewritten v2\n");
        sandbox.run("rm whiteout_base");
        sandbox.own_file("kept", b"kept bytes\n");
        sandbox.run("commit -m 'rewrite history'");
        sandbox.run("push --force");

        crate::support::cli_code(&other, "pull --rebase", 0);
        assert!(!other.join("displaced").exists());
        crate::support::assert_file(&other, "rewritten", b"rewritten v2\n");
        assert!(!other.join("whiteout_base").exists());
        crate::support::assert_file(&other, "kept", b"kept bytes\n");
        assert_eq!(
            backups_for_path(&other, "displaced"),
            vec![b"displaced bytes\n".to_vec()]
        );
        assert_eq!(
            backups_for_path(&other, "rewritten"),
            vec![b"rewritten v1\n".to_vec()]
        );
        assert_eq!(
            backups_for_path(&other, "whiteout_base"),
            vec![b"override v1\n".to_vec()]
        );
    }
}
