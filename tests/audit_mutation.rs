mod support;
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
    *" cat-file blob $PRIOR "*)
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
    fn replacing_manifest_rescues_staged_only_fork_and_whiteout_after_gc() {
        let sandbox = interrupted_repo();
        let path = sandbox.root.join(".overgit/manifest.json");
        let original = fs::read(&path).unwrap();
        let staged = br#"{"version":2,"entries":{"lost-whiteout":{"kind":"delete","base":{"mode":"100644","data":"dW5pcXVlIGZvcmsgYnl0ZXM="}}}}"#;
        fs::write(&path, staged).unwrap();
        sandbox.overlay("add .overgit/manifest.json");
        let oid = String::from_utf8(sandbox.overlay("rev-parse :.overgit/manifest.json")).unwrap();
        fs::write(&path, original).unwrap();
        sandbox.own_file("new", b"new\n");
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
        sandbox.overlay("gc --prune=now");
        sandbox.cli(&["git", "cat-file", "-e", oid.trim()], 1);
        let rescued = fs::read_dir(sandbox.root.join(".overgit/local/backups"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|directory| {
                fs::read(directory.join("path")).unwrap() == b".overgit/manifest.json"
            })
            .expect("staged manifest must remain recoverable after garbage collection");
        assert_eq!(fs::read(rescued.join("content")).unwrap(), staged);
        let recovery: serde_json::Value =
            serde_json::from_slice(&fs::read(rescued.join("recovery.json")).unwrap()).unwrap();
        assert_eq!(recovery["original_mode"], "100644");
        assert!(!rescued.join("snapshot.json").exists());
    }

    #[test]
    fn recovery_rescues_staged_only_content_added_after_an_interrupted_mutation() {
        let sandbox = interrupted_repo();
        sandbox.write("private", b"original unstaged bytes\n");
        let failure = sandbox.injected(&["add", "private"], "fail");
        assert_eq!(failure.status.code(), Some(1));
        assert!(sandbox.root.join(".overgit/local/mutation.json").is_file());
        // Clear the interrupted Git process's lock, then stage a new version that
        // exists only in the index, without creating its worktree file.
        fs::remove_file(sandbox.root.join(".overgit/gitdir/index.lock")).unwrap();
        let staged = b"external staged-only after failure\n";
        let oid = String::from_utf8(sandbox.git_input(
            &["--git-dir=.overgit/gitdir"],
            &["hash-object", "-w", "--stdin"],
            staged,
        ))
        .unwrap();
        sandbox.git(&[
            "--git-dir=.overgit/gitdir",
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            oid.trim(),
            "later-staged",
        ]);
        assert!(!sandbox.root.join("later-staged").exists());
        sandbox.run("doctor --fix");
        sandbox.git("--git-dir=.overgit/gitdir gc --prune=now");
        let mut rescued = false;
        for entry in fs::read_dir(sandbox.root.join(".overgit/local/backups")).unwrap() {
            let directory = entry.unwrap().path();
            if fs::read(directory.join("path")).unwrap() == b"later-staged" {
                assert_eq!(fs::read(directory.join("content")).unwrap(), staged);
                rescued = true;
            }
        }
        assert!(
            rescued,
            "rollback must preserve staged bytes, not only raw index references"
        );
        sandbox.assert_file("private", b"original unstaged bytes\n");
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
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
}
