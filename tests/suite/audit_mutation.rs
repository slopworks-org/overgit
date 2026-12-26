#[cfg(test)]
mod tests {
    use crate::support::assert_file;
    use crate::support::{OutputExt as _, Sandbox};
    use std::{fs, os::unix::process::ExitStatusExt as _, path::Path, process::Output};
    fn interrupted_repo() -> Sandbox {
        Sandbox::new(&[("base", b"base\n")])
            .without_transports()
            .initialized()
    }
    impl Sandbox {
        fn cli_at(&self, directory: &Path, arguments: &[&str], code: i32) -> Output {
            crate::support::checked(
                self.command(crate::support::OVERGIT)
                    .current_dir(directory)
                    .args(arguments),
                code,
            )
        }
        fn injected(&self, arguments: &[&str], mode: &str) -> Output {
            self.wrapped_cli(
                r#"
case "$*" in *"update-index --add --cacheinfo"*)
    if [ ! -e "$AUDIT_ONCE" ]; then
        touch "$AUDIT_ONCE"
        "$REAL_GIT" "$@" || exit $?
        if [ "$AUDIT_MODE" = kill ]; then kill -KILL "$PPID"; exit 0; fi
        : > "$AUDIT_ROOT/.overgit/gitdir/index.lock"
        exit 1
    fi ;;
esac"#,
            )
            .args(arguments)
            .env("AUDIT_ONCE", self.temporary.path().join("injected"))
            .env("AUDIT_ROOT", &self.root)
            .env("AUDIT_MODE", mode)
            .output()
            .unwrap()
        }
    }
    #[test]
    fn rollback_keeps_concurrent_staging_during_capture() {
        let sandbox = Sandbox::new(&[]).initialized();
        sandbox.commit_file("held", b"original", "overlay");
        sandbox.write("fresh", b"new addition");
        let prior = String::from_utf8(sandbox.overlay("rev-parse :held")).unwrap();
        let staged = b"independent staged bytes";
        let oid =
            String::from_utf8(sandbox.overlay_input(&["hash-object", "-w", "--stdin"], staged))
                .unwrap();
        let once = sandbox.temporary.path().join("staged");
        let output = sandbox
            .wrapped_cli(
                r#"
case " $* " in
    *" cat-file blob $PRIOR "*|*" cat-file --buffer --batch=%(objecttype) %(objectsize) "*)
        if [ ! -e "$ONCE" ]; then
            touch "$ONCE"
            "$REAL_GIT" update-index --add --cacheinfo "100644,$INCOMING,held" || exit $?
        fi ;;
    *" update-index --add --cacheinfo "*)
        if [ -e "$ONCE" ]; then
            "$REAL_GIT" "$@" || exit $?
            kill -KILL "$PPID"
            exit 0
        fi ;;
esac"#,
            )
            .env("PRIOR", prior.trim())
            .env("INCOMING", oid.trim())
            .env("ONCE", &once)
            .args(["add", "fresh"])
            .output()
            .unwrap();
        assert!(once.exists());
        assert_eq!(output.status.signal(), Some(9));
        assert!(sandbox.root.join(".overgit/local/mutation.json").is_file());
        sandbox.run("doctor --fix");
        assert_eq!(sandbox.overlay("show :held"), staged);
        assert!(sandbox.overlay("ls-files -- fresh").is_empty());
        sandbox.assert_file("fresh", b"new addition");
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
    }

    #[test]
    fn replacing_manifest_updates_index_without_creating_backups() {
        let sandbox = interrupted_repo();
        let path = sandbox.root.join(".overgit/manifest.json");
        let original = fs::read(&path).unwrap();
        let staged = br#"{"version":2,"entries":{"lost-whiteout":{"kind":"delete","base":{"mode":"100644","data":"dW5pcXVlIGZvcmsgYnl0ZXM="}}}}"#;
        fs::write(&path, staged).unwrap();
        sandbox.overlay("add .overgit/manifest.json");
        fs::write(&path, original).unwrap();
        sandbox.own_file("new", b"new\n");
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
    }

    #[test]
    fn recovery_restores_pre_mutation_state_cleanly_without_backups() {
        let sandbox = interrupted_repo();
        sandbox.write("private", b"original unstaged bytes\n");
        let failure = sandbox.injected(&["add", "private"], "fail");
        assert_eq!(failure.status.code(), Some(1));
        assert!(sandbox.root.join(".overgit/local/mutation.json").is_file());
        fs::remove_file(sandbox.root.join(".overgit/gitdir/index.lock")).unwrap();
        sandbox.run("doctor --fix");
        sandbox.assert_file("private", b"original unstaged bytes\n");
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
    }

    #[test]
    fn interrupted_masks_restore_files_flags_directories_and_previous_whiteouts() {
        for command in [&["rm", "dir"][..], &["rm", "--pattern", "SPEC.md"]] {
            let sandbox = Sandbox::new(&[
                ("SPEC.md", b"root spec"),
                ("dir/nested/SPEC.md", b"base child"),
                ("dir/empty/SPEC.md", b"previous whiteout"),
            ])
            .without_transports()
            .initialized();
            sandbox.run("rm SPEC.md dir/empty/SPEC.md");
            sandbox.own_file("dir/private", b"private child");
            let before = sandbox.ownership_state();
            assert_eq!(sandbox.injected(command, "kill").status.signal(), Some(9));
            if command.len() == 2 {
                sandbox.assert_paths(&[], &["dir"]);
            } else {
                sandbox.assert_paths(&["dir/private"], &["dir/nested/SPEC.md", "SPEC.md"]);
            }
            sandbox.run("doctor --fix");
            sandbox.assert_file("dir/nested/SPEC.md", b"base child");
            sandbox.assert_file("dir/private", b"private child");
            assert!(sandbox.root.join("dir/empty").is_dir());
            sandbox.assert_paths(
                &[],
                &[
                    "SPEC.md",
                    "dir/empty/SPEC.md",
                    ".overgit/local/mutation.json",
                ],
            );
            assert_eq!(sandbox.ownership_state(), before, "{command:?}");
        }
    }

    #[test]
    fn killed_mid_add_can_recover_without_losing_original_bytes() {
        let sandbox = interrupted_repo();
        let before_index = sandbox.read(".overgit/gitdir/index");
        let before_manifest = sandbox.read(".overgit/manifest.json");
        sandbox.write("private", b"original bytes before SIGKILL\n");
        let killed = sandbox.injected(&["add", "private"], "kill");
        assert_eq!(killed.status.signal(), Some(9));
        assert!(sandbox.root.join(".overgit/local/mutation.json").is_file());
        sandbox.run("doctor --fix");
        sandbox.assert_file("private", b"original bytes before SIGKILL\n");
        assert_eq!(sandbox.read(".overgit/gitdir/index"), before_index);
        assert_eq!(sandbox.read(".overgit/manifest.json"), before_manifest);
        assert!(sandbox.run("list --porcelain").stdout.is_empty());
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
    }

    #[test]
    fn recovering_one_worktree_preserves_sibling_exclusion_despite_invalid_manifest() {
        let sandbox = interrupted_repo();
        let sibling = sandbox.temporary.path().join("sibling");
        sandbox.cli(
            &[
                "worktree",
                "add",
                sibling.to_str().unwrap(),
                "-b",
                "sibling",
            ],
            0,
        );
        sandbox.write(".overgit/manifest.json", b"malformed\n");
        sandbox.git("--git-dir=.overgit/gitdir --work-tree=. add -f .overgit/manifest.json");
        sandbox.git("--git-dir=.overgit/gitdir commit -m 'damaged manifest'");
        let failed = sandbox.injected(&["doctor", "--fix", "--rebuild"], "fail");
        assert_eq!(failed.status.code(), Some(1));
        assert!(sandbox.root.join(".overgit/local/mutation.json").is_file());
        fs::remove_file(sandbox.root.join(".overgit/gitdir/index.lock")).unwrap();
        fs::write(sibling.join("sibling-private"), b"private sibling bytes\n").unwrap();
        sandbox.cli_at(&sibling, &["add", "sibling-private"], 0);
        sandbox.cli("doctor --fix", 4);
        let staged = sandbox
            .command("git")
            .current_dir(&sibling)
            .args(["add", "--all"])
            .output()
            .unwrap();
        staged.assert_success();
        let diff = sandbox
            .command("git")
            .current_dir(&sibling)
            .args(["diff", "--cached", "--name-only", "-z"])
            .output()
            .unwrap();
        assert!(diff.status.success());
        assert!(
            diff.stdout.is_empty(),
            "sibling private bytes leaked after unrelated recovery"
        );
        assert_file(&sibling, "sibling-private", b"private sibling bytes\n");
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
    }

    #[test]
    fn failed_attach_with_a_locked_base_index_never_exposes_overlay_bytes() {
        let sandbox = interrupted_repo();
        sandbox.own_file("base", b"private overlay\n");
        sandbox.run("commit -m 'private overlay'");
        sandbox.run("detach");
        sandbox.write(".git/index.lock", b"held by another Git process\n");
        sandbox.cli("attach", 1);
        sandbox.assert_file("base", b"base\n");
        assert!(sandbox.root.join(".overgit/local/detached.json").exists());
        fs::remove_file(sandbox.root.join(".git/index.lock")).unwrap();
        sandbox.git("add --all");
        assert!(sandbox.git("diff --cached --name-only").is_empty());
        sandbox.run("attach");
        sandbox.assert_file("base", b"private overlay\n");
    }

    #[test]
    fn recovery_skips_invalid_masked_manifest_during_expansion() {
        let sandbox = Sandbox::new(&[("Dir/file", b"base\n")])
            .without_transports()
            .initialized();
        sandbox.write("private", b"bytes\n");
        let failed = sandbox.injected(&["add", "private"], "fail");
        assert_eq!(failed.status.code(), Some(1));
        fs::remove_file(sandbox.root.join(".overgit/gitdir/index.lock")).unwrap();

        let journal_path = sandbox.root.join(".overgit/local/mutation.json");
        let mut journal: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        let invalid_manifest = br#"{"version":99,"entries":{},"opaque":["dir"]}"#;
        journal["manifest"]["data"] = serde_json::Value::String(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            invalid_manifest,
        ));
        fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

        // Recovery skips the invalid masked manifest and doctor repairs it cleanly.
        sandbox.run("doctor --fix");
        assert!(!journal_path.exists());
        sandbox.assert_file("private", b"bytes\n");
    }

    #[test]
    fn recovery_preserves_owned_untracked_exclusion_when_attached() {
        let sandbox = interrupted_repo();
        sandbox.own_file("private", b"secret overlay bytes\n");
        sandbox.write("second", b"second bytes\n");
        let failed = sandbox.injected(&["add", "second"], "fail");
        assert_eq!(failed.status.code(), Some(1));
        fs::remove_file(sandbox.root.join(".overgit/gitdir/index.lock")).unwrap();

        sandbox.run("doctor --fix");
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
        let exclude = fs::read_to_string(sandbox.root.join(".git/info/exclude")).unwrap();
        assert!(
            exclude.contains("/private"),
            "exclude missing /private:\n{exclude}"
        );
        sandbox.git("add --all");
        let staged = sandbox.git("diff --cached --name-only -z");
        let staged_paths: Vec<_> = staged
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .collect();
        assert!(
            !staged_paths.contains(&b"private".as_slice()),
            "owned untracked file leaked into base index: {staged_paths:?}"
        );
        sandbox.assert_file("private", b"secret overlay bytes\n");
    }

    #[test]
    fn recovery_keeps_concurrent_untracked_file_in_new_directory() {
        let sandbox = interrupted_repo();
        sandbox.write("private", b"bytes\n");
        let failed = sandbox.injected(&["add", "private"], "fail");
        assert_eq!(failed.status.code(), Some(1));
        fs::remove_file(sandbox.root.join(".overgit/gitdir/index.lock")).unwrap();

        let journal_path = sandbox.root.join(".overgit/local/mutation.json");
        let mut journal: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        journal["work"]["newdir/file"] = serde_json::Value::Null;
        journal["flags"]["newdir/file"] = serde_json::Value::Null;
        journal["directories"] = serde_json::json!({ "newdir": false });
        fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

        sandbox.write("newdir/untracked", b"keep me\n");
        sandbox.run("doctor --fix");
        assert!(!journal_path.exists());
        sandbox.assert_file("newdir/untracked", b"keep me\n");
    }

    #[test]
    fn recovery_protects_owned_untracked_file_when_manifest_is_invalid() {
        let sandbox = interrupted_repo();
        sandbox.own_file("private", b"secret overlay bytes\n");
        sandbox.write(".overgit/manifest.json", b"malformed\n");
        sandbox.git("--git-dir=.overgit/gitdir --work-tree=. add -f .overgit/manifest.json");
        sandbox.git("--git-dir=.overgit/gitdir commit -m 'damaged manifest'");
        let failed = sandbox.injected(&["doctor", "--fix", "--rebuild"], "fail");
        assert_eq!(failed.status.code(), Some(1));
        fs::remove_file(sandbox.root.join(".overgit/gitdir/index.lock")).unwrap();

        sandbox.cli("doctor --fix", 4);
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
        sandbox.git("add --all");
        assert!(sandbox.git("diff --cached --name-only -z").is_empty());
        sandbox.assert_file("private", b"secret overlay bytes\n");
    }

    #[test]
    fn stale_witness_index_lock_is_cleared_by_mutation() {
        let sandbox = interrupted_repo();
        let witness = sandbox.root.join(".overgit/gitdir/overgit-index-guard");
        let lock = sandbox.root.join(".overgit/gitdir/index.lock");
        fs::write(&witness, b"").unwrap();
        fs::hard_link(&witness, &lock).unwrap();

        sandbox.write("fresh", b"fresh bytes\n");
        sandbox.run("add fresh");
        assert!(!lock.exists());
        sandbox.assert_file("fresh", b"fresh bytes\n");
    }
}
