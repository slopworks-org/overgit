#[cfg(test)]
mod tests {
    use crate::support::{OutputExt as _, Sandbox};
    use std::fs;
    impl Sandbox {
        fn conflict(&self) {
            self.own_file("f", b"private overlay\n");
            self.run("detach");
            self.write("f", b"upstream\n");
            self.commit_base(&["f"], "upstream");
            self.run("attach");
        }
        fn collision(&self) {
            self.own_file("x", b"saved private overlay\n");
            self.write("x", b"upstream addition\n");
            self.commit_base(&["--force", "x"], "upstream adds x");
        }
        fn state(&self) -> [Vec<u8>; 5] {
            self.files([
                ".overgit/local/sync.json",
                ".overgit/gitdir/index",
                ".overgit/manifest.json",
                ".git/info/exclude",
                "f",
            ])
        }
    }

    #[test]
    fn malformed_base_tree_record_keeps_the_whiteout() {
        let sandbox = Sandbox::new(&[("f", b"base")]).initialized();
        sandbox.run("rm f");
        let manifest = sandbox.read(".overgit/manifest.json");
        let mut cli = sandbox.wrapped_cli(
            r#"case " $* " in *" ls-tree -z HEAD -- f "*) printf '\0'; exit 0;; esac"#,
        );
        crate::support::checked(cli.arg("sync"), 1);
        assert_eq!(sandbox.read(".overgit/manifest.json"), manifest);
        assert_eq!(sandbox.git("ls-files -v -- f"), b"S f\n");
        assert!(!sandbox.root.join(".overgit/local/sync.json").exists());
    }

    #[test]
    fn abort_restores_manifest_cleanly_without_backups() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        let path = sandbox.root.join(".overgit/manifest.json");
        let original = fs::read(&path).unwrap();
        sandbox.cli("sync", 3);
        let mut edited: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        edited["entries"]["unstaged-whiteout"] = serde_json::json!({
            "kind": "delete",
            "base": {"mode": "100644", "data": "dW5pcXVlIHVuc3RhZ2VkIGZvcms="}
        });
        let edited = serde_json::to_vec(&edited).unwrap();
        fs::write(&path, &edited).unwrap();
        sandbox.run("sync --abort");
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!sandbox.root.join(".overgit/local/sync.json").exists());
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
    }

    #[test]
    fn adopt_uses_saved_overlay_after_base_checkout_overwrites_an_addition() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.collision();
        sandbox.cli("sync", 3);
        sandbox.cli("resolve --adopt x", 3);
        let merged = fs::read_to_string(sandbox.root.join("x")).unwrap();
        assert!(merged.contains("saved private overlay"));
        assert!(merged.contains("upstream addition"));
        assert!(merged.contains("<<<<<<<"));
    }

    #[test]
    fn collision_drop_releases_the_base_file_without_backups() {
        for edit in [None, Some(&b"unstaged private edit\n"[..])] {
            let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
            sandbox.collision();
            if let Some(edit) = edit {
                sandbox.write("x", edit);
            }
            sandbox.cli("sync", 3);
            sandbox.run("resolve --drop x");
            assert!(!sandbox.root.join(".overgit/local/backups").exists());
            sandbox.assert_file("x", b"upstream addition\n");
        }
    }

    #[test]
    fn abort_restores_original_skip_and_assume_flags_without_normalizing() {
        let cases = [
            ("f_00", false, false),
            ("f_01", false, true),
            ("f_10", true, false),
            ("f_11", true, true),
        ];
        let sandbox = Sandbox::new(&[
            ("f_00", b"fork\n"),
            ("f_01", b"fork\n"),
            ("f_10", b"fork\n"),
            ("f_11", b"fork\n"),
        ])
        .initialized();
        for (name, _, _) in cases {
            sandbox.write(name, b"private overlay\n");
        }
        sandbox.run("add f_00 f_01 f_10 f_11");
        sandbox.run("detach");
        for (name, _, _) in cases {
            sandbox.write(name, b"upstream\n");
        }
        sandbox.commit_base(&["f_00", "f_01", "f_10", "f_11"], "upstream");
        sandbox.run("attach");
        for (name, skip, assume) in cases {
            for (flag, enabled) in [("skip-worktree", skip), ("assume-unchanged", assume)] {
                let prefix = if enabled { "--" } else { "--no-" };
                sandbox.git(&["update-index", &format!("{prefix}{flag}"), "--", name]);
            }
        }
        let before = sandbox.git("ls-files -v -z -- f_00 f_01 f_10 f_11");
        sandbox.cli("sync", 3);
        sandbox.run("sync --abort");
        assert_eq!(sandbox.git("ls-files -v -z -- f_00 f_01 f_10 f_11"), before);
    }

    #[test]
    fn pending_sync_dry_run_reports_attention_without_mutating_any_snapshot() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        sandbox.cli("sync", 3);
        let before = sandbox.state();
        let flags = sandbox.git("ls-files -v -z");
        sandbox.cli("sync --dry-run", 4);
        assert_eq!(sandbox.state(), before);
        assert_eq!(sandbox.git("ls-files -v -z"), flags);
    }

    #[test]
    fn missing_sync_input_is_attention_in_dry_run_and_real_sync() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        fs::remove_file(sandbox.root.join("f")).unwrap();
        sandbox.cli("sync --dry-run", 4);
        let output = sandbox.cli("sync", 4);
        assert!(!output.stdout_text().contains("already up to date"));
        assert!(!sandbox.root.join(".overgit/local/sync.json").exists());
        assert!(!sandbox.root.join("f").exists());
    }
    #[test]
    fn abort_keeps_a_split_index_usable_after_its_shared_file_disappears() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        sandbox.overlay("update-index --split-index");
        let raw = sandbox.read(".overgit/gitdir/index");
        let shared = sandbox.overlay("rev-parse --shared-index-path");
        let shared = sandbox.root.join(String::from_utf8(shared).unwrap().trim());
        assert!(shared.exists());
        sandbox.cli("sync", 3);
        fs::remove_file(shared).unwrap();
        sandbox.run("sync --abort");
        assert_eq!(sandbox.read(".overgit/gitdir/index"), raw);
        sandbox.overlay("ls-files --stage");
        assert_eq!(sandbox.overlay("show :f"), b"private overlay\n");
    }
    #[test]
    fn pending_binary_snapshots_are_inspectable_without_changing_the_sync() {
        use base64::Engine as _;
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.write("f", b"fork\0binary");
        sandbox.commit_base(&["f"], "binary base");
        sandbox.own_file("f", b"private\0binary");
        sandbox.run("detach");
        sandbox.write("f", b"upstream\0binary");
        sandbox.commit_base(&["f"], "binary upstream");
        sandbox.run("attach");
        sandbox.cli("sync", 3);
        let before = sandbox.state();
        let report = sandbox.run("sync --inspect f").json();
        assert_eq!(report["situation"], "binary");
        assert_eq!(
            report["ours"]["data"],
            base64::engine::general_purpose::STANDARD.encode(b"private\0binary")
        );
        assert_eq!(
            report["upstream"]["data"],
            base64::engine::general_purpose::STANDARD.encode(b"upstream\0binary")
        );
        assert_eq!(sandbox.state(), before);
    }

    #[test]
    fn abort_does_not_rollback_unrelated_new_base_staging() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        sandbox.git("update-index --no-skip-worktree -- f");
        sandbox.cli("sync", 3);
        sandbox.write("unrelated", b"new staged work\n");
        sandbox.git("add unrelated");
        let staged = sandbox.git("diff --cached --binary");
        sandbox.run("sync --abort");
        assert_eq!(sandbox.git("diff --cached --binary"), staged);
        assert_eq!(sandbox.git("ls-files -v -z -- f"), b"H f\0");
    }
    #[test]
    fn sync_uses_saved_override_when_worktree_was_replaced_by_base_checkout() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        sandbox.git("update-index --no-skip-worktree -- f");
        sandbox.git("checkout -- f");
        sandbox.assert_file("f", b"upstream\n");
        sandbox.cli("sync", 3);
        let markers = fs::read_to_string(sandbox.root.join("f")).unwrap();
        assert!(markers.contains("private overlay"));
        assert!(markers.contains("upstream"));
        assert!(markers.contains("<<<<<<<"));
    }
    #[test]
    fn abort_recreates_original_staged_blob_pruned_after_a_clean_sibling_merge() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.write("clean", b"a\nb\nc\nd\n");
        sandbox.commit_base(&["clean"], "clean base");
        sandbox.write("f", b"private conflict\n");
        sandbox.write("clean", b"ours\nb\nc\nd\n");
        sandbox.run("add f clean");
        let original = sandbox.overlay("rev-parse :clean");
        let original = String::from_utf8(original).unwrap();
        sandbox.run("detach");
        sandbox.write("f", b"upstream conflict\n");
        sandbox.write("clean", b"a\nb\nc\ntheirs\n");
        sandbox.commit_base(&["f", "clean"], "base moves");
        sandbox.run("attach");
        sandbox.cli("sync", 3);
        sandbox.overlay("gc --prune=now");
        let absent = sandbox.output(&["git", "cat-file", "-e", original.trim()]);
        assert!(
            !absent.status.success(),
            "fixture must actually prune the old uncommitted blob"
        );
        sandbox.run("sync --abort");
        assert_eq!(sandbox.overlay("show :clean"), b"ours\nb\nc\nd\n");
    }

    #[test]
    fn abort_restores_overlay_index_without_creating_backups() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        sandbox.cli("sync", 3);
        sandbox.write("f", b"new staged resolution\n");
        sandbox.write("fresh", b"new staged-only path\n");
        sandbox.overlay("add --force f fresh");
        fs::remove_file(sandbox.root.join("f")).unwrap();
        fs::remove_file(sandbox.root.join("fresh")).unwrap();
        sandbox.run("sync --abort");
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
        assert_eq!(sandbox.overlay("show :f"), b"private overlay\n");
    }

    #[test]
    fn abort_recreates_pruned_index_payloads_outside_the_selected_sync_paths() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        sandbox.own_file("outside", b"outside selected sync\n");
        let original = String::from_utf8(sandbox.overlay("rev-parse :outside")).unwrap();
        sandbox.cli("sync --only f", 3);
        sandbox.overlay("update-index --force-remove -- outside");
        sandbox.overlay("gc --prune=now");
        assert!(
            !sandbox
                .output(&["git", "cat-file", "-e", original.trim()])
                .status
                .success()
        );
        sandbox.run("sync --abort");
        assert_eq!(sandbox.overlay("show :outside"), b"outside selected sync\n");
    }
    #[test]
    fn abort_refuses_an_external_unmerged_overlay_index_before_changing_work() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        sandbox.cli("sync", 3);
        let oid = String::from_utf8(sandbox.overlay("rev-parse :f")).unwrap();
        let oid = oid.trim();
        let stages = format!(
            "0 {}\tf\n100644 {oid} 1\tf\n100644 {oid} 2\tf\n100644 {oid} 3\tf\n",
            "0".repeat(oid.len())
        );
        sandbox.overlay_input(&["update-index", "--index-info"], stages.as_bytes());
        let before = sandbox.state();
        sandbox.cli("sync --abort", 1);
        assert_eq!(sandbox.state(), before);
        assert!(!sandbox.root.join(".overgit/gitdir/index.lock").exists());
    }

    #[test]
    fn abort_preflights_invalid_external_staged_symlinks() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        sandbox.cli("sync", 3);
        for target in [&b""[..], b"a\0b"] {
            let oid =
                String::from_utf8(sandbox.overlay_input(&["hash-object", "-w", "--stdin"], target))
                    .unwrap();
            sandbox.overlay(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("120000,{},link", oid.trim()),
            ]);
            let before = sandbox.state();
            sandbox.cli("sync --abort", 1);
            assert_eq!(sandbox.state(), before);
        }
    }

    #[test]
    fn concurrent_staging_during_sync_saves_one_index_generation() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        let blob = |data: &[u8]| {
            String::from_utf8(sandbox.overlay_input(&["hash-object", "-w", "--stdin"], data))
                .unwrap()
                .trim()
                .to_owned()
        };
        let original = blob(b"prior staging");
        let incoming = blob(b"during staging");
        sandbox.overlay(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{original},outside"),
        ]);
        let once = sandbox.temporary.path().join("staged");
        let mut cli = sandbox.wrapped_cli(
            r#"
case " $* " in *" cat-file blob $TRIGGER "*|*" cat-file --buffer --batch=%(objecttype) %(objectsize) "*)
    if [ ! -e "$ONCE" ]; then
        touch "$ONCE"
        "$REAL_GIT" update-index --add --cacheinfo "100644,$INCOMING,during" || exit $?
    fi ;;
esac"#,
        );
        crate::support::checked(
            cli.env("TRIGGER", original)
                .env("INCOMING", &incoming)
                .env("ONCE", &once)
                .arg("sync"),
            3,
        );
        assert!(once.is_file());
        sandbox.overlay("update-index --force-remove -- during");
        sandbox.overlay("gc --prune=now");
        sandbox.reject(&["git", "cat-file", "-e", &incoming]);
        sandbox.run("sync --abort");
        assert_eq!(sandbox.overlay("show :outside"), b"prior staging");
        assert!(sandbox.overlay("ls-files --stage -- during").is_empty());
    }

    #[test]
    fn sync_conflict_markers_never_create_backups() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.conflict();
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
        sandbox.cli("sync", 3);
        let markers = fs::read_to_string(sandbox.root.join("f")).unwrap();
        assert!(markers.contains("<<<<<<<"));
        assert!(!sandbox.root.join(".overgit/local/backups").exists());

        let edited = Sandbox::new(&[("f", b"fork\n")]).initialized();
        edited.conflict();
        edited.write("f", b"unstaged edit\n");
        edited.cli("sync", 3);
        let markers = fs::read_to_string(edited.root.join("f")).unwrap();
        assert!(markers.contains("<<<<<<<"));
        assert!(markers.contains("unstaged edit"));
        assert!(!edited.root.join(".overgit/local/backups").exists());
    }
}
