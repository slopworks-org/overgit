#[cfg(test)]
mod tests {
    use crate::support::{
        OutputExt as _, Sandbox, assert_file, checked, cli, cli_code, clone_base, command, git_ok,
        row, write,
    };
    use std::{
        fs,
        os::unix::fs::symlink,
        path::{Path, PathBuf},
    };

    fn assert_not_nested_git_repo(root: &Path) {
        let canonical = root.canonicalize().unwrap();
        let overgit_dir = canonical.join(".overgit");
        let with_ceiling = command("git", &overgit_dir)
            .env("GIT_CEILING_DIRECTORIES", &canonical)
            .args(["rev-parse", "--git-dir"])
            .output()
            .unwrap();
        assert!(
            !with_ceiling.status.success(),
            ".overgit should not be discovered as a nested Git repo: {}",
            with_ceiling.stdout_text()
        );
        let toplevel =
            String::from_utf8(git_ok(&overgit_dir, "rev-parse --show-toplevel")).unwrap();
        assert_eq!(
            Path::new(toplevel.trim()).canonicalize().unwrap(),
            canonical
        );
    }

    fn convert_main_to_legacy(root: &Path) {
        let preferred = root.join(".overgit/gitdir");
        let legacy = root.join(".overgit/.git");
        fs::rename(&preferred, &legacy).unwrap();
    }

    fn make_legacy_pair(sandbox: &Sandbox, linked_name: &str) -> PathBuf {
        sandbox.commit_file("owned.txt", b"overlay content\n", "own");
        let linked = sandbox.temporary.path().join(linked_name);
        sandbox.run(&["worktree", "add", linked.to_str().unwrap(), "-b", "topic"]);
        let child_preferred = linked.join(".overgit/gitdir");
        let child_legacy = linked.join(".overgit/.git");
        let raw_gitfile = fs::read_to_string(&child_preferred).unwrap();
        let old_admin_dir = PathBuf::from(raw_gitfile.trim().strip_prefix("gitdir: ").unwrap());
        let id = old_admin_dir.file_name().unwrap().to_owned();

        // Move main from .overgit/gitdir -> .overgit/.git and child from .overgit/gitdir -> .overgit/.git.
        convert_main_to_legacy(&sandbox.root);
        let new_admin_dir = sandbox.root.join(".overgit/.git/worktrees").join(&id);
        fs::rename(&child_preferred, &child_legacy).unwrap();
        fs::write(
            &child_legacy,
            format!("gitdir: {}\n", new_admin_dir.display()),
        )
        .unwrap();
        fs::write(
            new_admin_dir.join("gitdir"),
            format!("{}\n", child_legacy.canonicalize().unwrap().display()),
        )
        .unwrap();
        // Reset info/exclude to old legacy pattern so doctor --fix also upgrades excludes.
        fs::write(
            sandbox.root.join(".overgit/.git/info/exclude"),
            b"/.git\n/.overgit/.git/\n/.overgit/local/\n",
        )
        .unwrap();
        linked
    }

    #[test]
    fn new_init_clone_and_worktree_use_gitdir_without_nested_repo() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        assert!(sandbox.root.join(".overgit/gitdir").is_dir());
        assert!(!sandbox.root.join(".overgit/.git").exists());
        assert_not_nested_git_repo(&sandbox.root);

        sandbox.commit_file("owned.txt", b"mine\n", "own");
        assert_eq!(
            String::from_utf8(sandbox.overlay("config --worktree --get core.worktree"))
                .unwrap()
                .trim(),
            "../.."
        );

        // Clone into a new directory via --base and inspect config/layout.
        let cloned = sandbox.temporary.path().join("cloned");
        cli_code(
            sandbox.temporary.path(),
            &[
                "clone",
                sandbox.root.join(".overgit/gitdir").to_str().unwrap(),
                cloned.to_str().unwrap(),
                "--base",
                sandbox.root.to_str().unwrap(),
            ],
            0,
        );
        assert!(cloned.join(".overgit/gitdir").is_dir());
        assert!(!cloned.join(".overgit/.git").exists());
        assert_not_nested_git_repo(&cloned);
        assert_file(&cloned, "owned.txt", b"mine\n");
        let fetch_spec =
            String::from_utf8(cli_code(&cloned, "git config --get remote.origin.fetch", 0).stdout)
                .unwrap();
        assert_eq!(fetch_spec.trim(), "+refs/heads/*:refs/remotes/origin/*");
        let clone_wt = String::from_utf8(
            cli_code(&cloned, "git config --worktree --get core.worktree", 0).stdout,
        )
        .unwrap();
        assert_eq!(clone_wt.trim(), "../..");
        assert!(
            cli_code(&cloned, "git rev-parse --verify HEAD", 0)
                .status
                .success()
        );

        // Paired worktree add, list, pull, base, hooks, prune, and remove.
        let linked = sandbox.temporary.path().join("linked");
        sandbox.run(&["worktree", "add", linked.to_str().unwrap(), "-b", "linked"]);
        assert!(linked.join(".overgit/gitdir").is_file());
        assert!(!linked.join(".overgit/.git").exists());
        assert_not_nested_git_repo(&linked);
        assert_file(&linked, "owned.txt", b"mine\n");

        sandbox.run("hooks install");
        fs::remove_file(sandbox.root.join("owned.txt")).unwrap();
        sandbox.run("base checkout -b base-branch");
        sandbox.assert_file("owned.txt", b"mine\n");

        sandbox.commit_file("owned.txt", b"updated on main\n", "update");
        cli_code(
            &cloned,
            &[
                "pull",
                "--ff-only",
                sandbox.root.join(".overgit/gitdir").to_str().unwrap(),
                "HEAD",
            ],
            0,
        );
        assert_file(&cloned, "owned.txt", b"updated on main\n");

        let wt_list = sandbox.run("worktree list").stdout_text().into_owned();
        assert!(wt_list.contains("linked"));
        sandbox.run("git worktree prune");
        let ov_list = String::from_utf8(sandbox.overlay("worktree list")).unwrap();
        assert!(ov_list.contains("linked/.overgit/gitdir"));
        sandbox.run(&["worktree", "remove", linked.to_str().unwrap()]);
        assert!(!linked.exists());
    }

    #[test]
    fn legacy_overlay_gitdir_remains_functional_for_normal_commands_and_hooks() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let linked = make_legacy_pair(&sandbox, "legacy-linked");

        for root in [&sandbox.root, &linked] {
            cli_code(root, "status", 0);
            write(root, "extra.txt", b"legacy extra\n");
            cli_code(root, "add extra.txt", 0);
            cli_code(root, "commit -m 'legacy commit'", 0);
            fs::remove_file(root.join("extra.txt")).unwrap();
            cli_code(root, "attach", 0);
            assert_file(root, "extra.txt", b"legacy extra\n");
            cli_code(root, "base status --short", 0);
            cli_code(root, "git rev-parse --git-dir", 0);
        }

        sandbox.run("hooks install");
        fs::remove_file(sandbox.root.join("owned.txt")).unwrap();
        git_ok(&sandbox.root, "checkout -b legacy-hook-test");
        sandbox.assert_file("owned.txt", b"overlay content\n");
    }

    #[test]
    fn doctor_fix_migrates_standalone_main_refreshes_stale_hooks_and_updates_excludes() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");
        convert_main_to_legacy(&sandbox.root);
        fs::write(
            sandbox.root.join(".overgit/.git/info/exclude"),
            b"/.git\n/.overgit/.git/\n/.overgit/local/\n",
        )
        .unwrap();

        // Install a stale managed hook only on post-checkout; leave post-merge/post-rewrite absent.
        let exe = crate::support::overgit_bin();
        let stale_hook = format!(
            "#!/bin/sh\n# BEGIN overgit managed hook\n(\n  if [ \"${{OVERGIT_SKIP_HOOKS:-}}\" != 1 ] && overgit_hook_root=$(git rev-parse --show-toplevel 2>/dev/null && printf .); then\n    overgit_hook_root=${{overgit_hook_root%.}}\n    overgit_hook_root=${{overgit_hook_root%?}}\n    if [ -n \"$overgit_hook_root\" ] && [ -e \"$overgit_hook_root/.overgit/.git\" ]; then\n      '{exe}' -C \"$overgit_hook_root\" apply >/dev/null\n    fi\n  fi\n) </dev/null || true\n# END overgit managed hook\necho user-body\n"
        );
        sandbox.write(".git/hooks/post-checkout", stale_hook.as_bytes());
        sandbox.chmod(".git/hooks/post-checkout", 0o755);

        let before = sandbox.cli("doctor --porcelain", 4).json();
        assert!(
            row(
                &before,
                &serde_json::json!({"code": "legacy-overlay-gitdir", "fixable": true})
            )
            .is_some()
        );
        assert!(
            row(
                &before,
                &serde_json::json!({"code": "stale-managed-hooks", "fixable": true})
            )
            .is_some()
        );

        let fix_out = sandbox.run("doctor --fix --porcelain").json();
        assert!(fix_out.as_array().unwrap().is_empty());

        assert!(sandbox.root.join(".overgit/gitdir").is_dir());
        assert!(!sandbox.root.join(".overgit/.git").exists());
        assert_not_nested_git_repo(&sandbox.root);
        assert!(!sandbox.root.join(".git/hooks/post-merge").exists());
        assert!(!sandbox.root.join(".git/hooks/post-rewrite").exists());

        let refreshed_hook =
            fs::read_to_string(sandbox.root.join(".git/hooks/post-checkout")).unwrap();
        assert!(refreshed_hook.contains(".overgit/gitdir"));
        assert!(refreshed_hook.contains(".overgit/.git"));
        assert!(refreshed_hook.contains("attach >/dev/null"));
        assert!(!refreshed_hook.contains("apply >/dev/null"));
        assert!(refreshed_hook.contains("echo user-body"));

        let exclude =
            fs::read_to_string(sandbox.root.join(".overgit/gitdir/info/exclude")).unwrap();
        assert!(exclude.contains("/.overgit/gitdir\n"));
        assert!(exclude.contains("/.overgit/.git\n"));

        // Verify the refreshed hook works after migration.
        fs::remove_file(sandbox.root.join("owned.txt")).unwrap();
        git_ok(&sandbox.root, "checkout -b after-migrate");
        sandbox.assert_file("owned.txt", b"overlay\n");
    }

    #[test]
    fn doctor_fix_migrates_main_and_linked_worktree_together() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let linked = make_legacy_pair(&sandbox, "linked-migrate");

        sandbox.run("doctor --fix");
        assert!(sandbox.root.join(".overgit/gitdir").is_dir());
        assert!(!sandbox.root.join(".overgit/.git").exists());
        assert!(linked.join(".overgit/gitdir").is_file());
        assert!(!linked.join(".overgit/.git").exists());
        assert_not_nested_git_repo(&sandbox.root);
        assert_not_nested_git_repo(&linked);

        cli_code(&linked, "doctor", 0);
        cli_code(&linked, "status", 0);
        write(&linked, "linked-file.txt", b"from linked\n");
        cli_code(&linked, "add linked-file.txt", 0);
        cli_code(&linked, "commit -m 'post-migrate linked'", 0);

        let list = sandbox.run("worktree list").stdout_text().into_owned();
        assert!(list.contains("linked-migrate"));
        sandbox.run("git worktree prune");
        assert!(
            String::from_utf8(sandbox.overlay("worktree list"))
                .unwrap()
                .contains("linked-migrate/.overgit/gitdir")
        );
        sandbox.run(&["worktree", "remove", linked.to_str().unwrap()]);
        assert!(!linked.exists());
    }

    #[test]
    fn doctor_fix_auto_prunes_unlocked_stale_worktree_and_migrates_reachable_worktree() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let stale = make_legacy_pair(&sandbox, "deleted-linked");
        let stale_admin_id = fs::read_to_string(stale.join(".overgit/.git"))
            .unwrap()
            .trim()
            .strip_prefix("gitdir: ")
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_owned();

        // Add a second reachable linked worktree using legacy .overgit/.git layout.
        let reachable = sandbox.temporary.path().join("reachable-linked");
        sandbox.run(&["worktree", "add", reachable.to_str().unwrap(), "-b", "keep"]);
        let reach_preferred = reachable.join(".overgit/gitdir");
        let reach_legacy = reachable.join(".overgit/.git");
        let reach_admin_raw = fs::read_to_string(&reach_preferred).unwrap();
        let reach_id = PathBuf::from(reach_admin_raw.trim().strip_prefix("gitdir: ").unwrap())
            .file_name()
            .unwrap()
            .to_owned();
        let reach_admin = sandbox.root.join(".overgit/.git/worktrees").join(&reach_id);
        fs::rename(&reach_preferred, &reach_legacy).unwrap();
        fs::write(
            &reach_legacy,
            format!("gitdir: {}\n", reach_admin.display()),
        )
        .unwrap();
        fs::write(
            reach_admin.join("gitdir"),
            format!("{}\n", reach_legacy.canonicalize().unwrap().display()),
        )
        .unwrap();

        // Delete the stale unlocked worktree directory.
        fs::remove_dir_all(&stale).unwrap();

        let before = sandbox.cli("doctor --porcelain", 4).json();
        let finding = row(
            &before,
            &serde_json::json!({"code": "legacy-overlay-gitdir"}),
        )
        .unwrap();
        assert_eq!(finding["fixable"], true, "{before}");
        assert!(
            finding["message"]
                .as_str()
                .unwrap()
                .contains("stale unlocked worktree"),
            "{finding}"
        );

        let fix_out = sandbox.run("doctor --fix").stdout_text().into_owned();
        assert!(
            fix_out.contains("fixed: pruned 1 stale overlay worktree"),
            "{fix_out}"
        );
        assert!(
            fix_out.contains("fixed: migrated .overgit/.git to .overgit/gitdir"),
            "{fix_out}"
        );
        assert!(fix_out.contains("healthy"), "{fix_out}");

        assert!(sandbox.root.join(".overgit/gitdir").is_dir());
        assert!(!sandbox.root.join(".overgit/.git").exists());
        assert!(
            !sandbox
                .root
                .join(".overgit/gitdir/worktrees")
                .join(&stale_admin_id)
                .exists()
        );
        assert!(reachable.join(".overgit/gitdir").is_file());
        assert!(!reachable.join(".overgit/.git").exists());
        assert_not_nested_git_repo(&sandbox.root);
        assert_not_nested_git_repo(&reachable);

        cli_code(&reachable, "doctor", 0);
        cli_code(&reachable, "status", 0);
        assert_file(&reachable, "owned.txt", b"overlay content\n");
    }

    #[test]
    fn doctor_fix_skips_main_migration_when_linked_worktree_is_locked_and_unreachable() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let linked = make_legacy_pair(&sandbox, "locked-linked");
        let admin_id = PathBuf::from(
            fs::read_to_string(linked.join(".overgit/.git"))
                .unwrap()
                .trim()
                .strip_prefix("gitdir: ")
                .unwrap(),
        )
        .file_name()
        .unwrap()
        .to_owned();
        sandbox.run(&[
            "git",
            "worktree",
            "lock",
            "--reason",
            "external drive",
            linked.join(".overgit").to_str().unwrap(),
        ]);
        fs::remove_dir_all(&linked).unwrap();

        let before = sandbox.cli("doctor --porcelain", 4).json();
        let finding = row(
            &before,
            &serde_json::json!({"code": "legacy-overlay-gitdir"}),
        )
        .unwrap();
        assert_eq!(finding["fixable"], false, "{before}");
        let hint = finding["hint"].as_str().unwrap();
        assert!(hint.contains("overgit git worktree unlock"), "{hint}");
        assert!(hint.contains("overgit worktree prune"), "{hint}");

        let after = sandbox.cli("doctor --fix --porcelain", 4).json();
        assert!(
            row(
                &after,
                &serde_json::json!({"code": "legacy-overlay-gitdir", "fixable": false})
            )
            .is_some()
        );
        assert!(sandbox.root.join(".overgit/.git").is_dir());
        assert!(!sandbox.root.join(".overgit/gitdir").exists());
        assert!(
            sandbox
                .root
                .join(".overgit/.git/worktrees")
                .join(&admin_id)
                .join("locked")
                .exists()
        );
    }

    #[test]
    fn doctor_fix_skips_main_migration_when_reachable_worktree_gitfile_is_invalid() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let linked = make_legacy_pair(&sandbox, "invalid-gitfile-linked");
        fs::write(linked.join(".overgit/.git"), b"corrupt gitfile\n").unwrap();

        let before = sandbox.cli("doctor --porcelain", 4).json();
        let finding = row(
            &before,
            &serde_json::json!({"code": "legacy-overlay-gitdir"}),
        )
        .unwrap();
        assert_eq!(finding["fixable"], false, "{before}");

        let after = sandbox.cli("doctor --fix --porcelain", 4).json();
        assert!(
            row(
                &after,
                &serde_json::json!({"code": "legacy-overlay-gitdir", "fixable": false})
            )
            .is_some()
        );
        assert!(sandbox.root.join(".overgit/.git").is_dir());
        assert!(!sandbox.root.join(".overgit/gitdir").exists());
    }

    #[test]
    fn worktree_prune_handles_dry_run_locked_and_reachable_from_main_and_linked() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");

        // Clean repository: dry-run and real prune exit 0.
        let clean_dry = sandbox
            .run("worktree prune --dry-run")
            .stdout_text()
            .into_owned();
        assert!(
            clean_dry.contains("no stale overlay worktrees to prune"),
            "{clean_dry}"
        );
        let clean = sandbox.run("worktree prune").stdout_text().into_owned();
        assert!(
            clean.contains("no stale overlay worktrees to prune"),
            "{clean}"
        );

        let stale_unlocked = sandbox.temporary.path().join("stale-unlocked");
        let stale_locked = sandbox.temporary.path().join("stale-locked");
        let reachable = sandbox.temporary.path().join("reachable");
        sandbox.run(&[
            "worktree",
            "add",
            stale_unlocked.to_str().unwrap(),
            "-b",
            "u",
        ]);
        sandbox.run(&["worktree", "add", stale_locked.to_str().unwrap(), "-b", "l"]);
        sandbox.run(&["worktree", "add", reachable.to_str().unwrap(), "-b", "r"]);

        let unlocked_admin = read_linked_admin_dir(&stale_unlocked);
        let locked_admin = read_linked_admin_dir(&stale_locked);
        let reach_admin = read_linked_admin_dir(&reachable);

        sandbox.run(&[
            "git",
            "worktree",
            "lock",
            "--reason",
            "offline",
            stale_locked.join(".overgit/gitdir").to_str().unwrap(),
        ]);
        fs::remove_dir_all(&stale_unlocked).unwrap();
        fs::remove_dir_all(&stale_locked).unwrap();

        // Dry-run from main reports unlocked stale (exit 4) and skipped locked without deleting anything.
        let dry_out = sandbox
            .cli("worktree prune --dry-run", 4)
            .stdout_text()
            .into_owned();
        assert!(
            dry_out.contains("would prune stale overlay worktree"),
            "{dry_out}"
        );
        assert!(
            dry_out.contains("skipped: locked overlay worktree"),
            "{dry_out}"
        );
        assert!(
            dry_out.contains("offline; unlock it before pruning"),
            "{dry_out}"
        );
        assert!(
            dry_out.contains("overgit git worktree unlock <path>"),
            "{dry_out}"
        );
        assert!(
            dry_out.contains("\n\ninfo: would prune stale overlay worktree"),
            "{dry_out:?}"
        );
        assert!(unlocked_admin.exists());
        assert!(locked_admin.exists());
        assert!(reach_admin.exists());

        // Real prune from linked worktree prunes ONLY the unlocked unreachable entry.
        let prune_out = cli_code(&reachable, "worktree prune", 0)
            .stdout_text()
            .into_owned();
        assert!(
            prune_out.contains("pruned stale overlay worktree"),
            "{prune_out}"
        );
        assert!(
            prune_out.contains("skipped: locked overlay worktree"),
            "{prune_out}"
        );
        assert!(
            prune_out.contains("offline; unlock it before pruning"),
            "{prune_out}"
        );
        assert!(
            prune_out.contains("\n\nfixed: pruned stale overlay worktree"),
            "{prune_out:?}"
        );
        assert!(!unlocked_admin.exists());
        assert!(locked_admin.exists());
        assert!(reach_admin.exists());

        // Subsequent dry-run exits 0 (only locked remains).
        let after_dry = sandbox
            .cli("worktree prune --dry-run", 0)
            .stdout_text()
            .into_owned();
        assert!(
            after_dry.contains("skipped: locked overlay worktree"),
            "{after_dry}"
        );
        assert!(locked_admin.exists());
        assert!(reach_admin.exists());
        cli_code(&reachable, "status", 0);
    }

    #[test]
    fn doctor_fix_on_standalone_linked_worktree_updates_admin_gitdir_safely() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let linked = make_legacy_pair(&sandbox, "standalone-linked");

        cli_code(&linked, "doctor --fix", 0);
        assert!(linked.join(".overgit/gitdir").is_file());
        assert!(!linked.join(".overgit/.git").exists());
        assert!(sandbox.root.join(".overgit/.git").is_dir());
        assert!(!sandbox.root.join(".overgit/gitdir").exists());
        assert_not_nested_git_repo(&linked);

        // Main remains valid and can later migrate cleanly too.
        sandbox.run("status");
        sandbox.run("doctor --fix");
        assert!(sandbox.root.join(".overgit/gitdir").is_dir());
        assert!(!sandbox.root.join(".overgit/.git").exists());
        cli_code(&linked, "doctor", 0);
        cli_code(&linked, "status", 0);
    }

    #[test]
    fn external_worktree_checkout_inside_overgit_is_diagnosed_and_never_clobbered() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");
        convert_main_to_legacy(&sandbox.root);

        for no_checkout in [false, true] {
            let wt_name = if no_checkout {
                "ext-wt-nocheckout"
            } else {
                "ext-wt"
            };
            let ext_wt = sandbox.temporary.path().join(wt_name);
            git_ok(
                &sandbox.root,
                &["worktree", "add", ext_wt.to_str().unwrap(), "-b", wt_name],
            );
            let mut args = vec!["worktree", "add"];
            if no_checkout {
                args.push("--no-checkout");
            }
            let ext_branch = format!("ov-{wt_name}");
            let ext_overgit = ext_wt.join(".overgit");
            args.extend(["-b", &ext_branch, ext_overgit.to_str().unwrap(), "HEAD"]);
            checked(
                command("git", &sandbox.root.join(".overgit/.git")).args(&args),
                0,
            );
            assert!(!ext_wt.join(".overgit/manifest.json").exists());

            let report = cli_code(&ext_wt, "doctor --porcelain", 4).json();
            let finding = row(
                &report,
                &serde_json::json!({"code": "external-overlay-worktree", "path": ".overgit"}),
            )
            .unwrap();
            assert_eq!(finding["severity"], "warning");
            assert_eq!(finding["fixable"], false);

            // Place a sentinel file under .overgit and run doctor --fix; nothing must be modified or migrated.
            let sentinel = ext_wt.join(".overgit/user-sentinel");
            fs::write(&sentinel, b"preserve me\n").unwrap();
            let fix_report = cli_code(&ext_wt, "doctor --fix --porcelain", 4).json();
            assert!(
                row(
                    &fix_report,
                    &serde_json::json!({"code": "external-overlay-worktree"})
                )
                .is_some()
            );
            assert!(!ext_wt.join(".overgit/manifest.json").exists());
            assert!(ext_wt.join(".overgit/.git").is_file());
            assert!(!ext_wt.join(".overgit/gitdir").exists());
            assert_eq!(fs::read(&sentinel).unwrap(), b"preserve me\n");

            for failing_cmd in [
                vec!["status"],
                vec!["attach"],
                vec![
                    "clone",
                    sandbox.root.join(".overgit/.git").to_str().unwrap(),
                ],
            ] {
                let err = cli(&ext_wt, &failing_cmd);
                assert!(!err.status.success(), "{failing_cmd:?}");
                let stderr = err.stderr_text();
                assert!(
                    stderr.contains(".overgit/") && stderr.contains("overgit doctor"),
                    "{failing_cmd:?}: {stderr}"
                );
            }

            // Hook apply failure on base checkout also reports external worktree diagnostic.
            sandbox.run("hooks install");
            let hook_out = command("git", &ext_wt)
                .args(["checkout", "-b", &format!("hook-{wt_name}")])
                .output()
                .unwrap();
            hook_out.assert_success();
            assert!(
                hook_out.stderr_text().contains("overgit doctor"),
                "{}",
                hook_out.stderr_text()
            );
        }
    }

    #[test]
    fn conflicting_gitdir_and_legacy_dot_git_are_reported_and_both_preserved() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");
        let outside = sandbox.temporary.path().join("legacy-copy");
        clone_base(sandbox.temporary.path(), &sandbox.root, &outside);
        fs::rename(outside.join(".git"), sandbox.root.join(".overgit/.git")).unwrap();

        let report = sandbox.cli("doctor --porcelain", 4).json();
        assert!(
            row(
                &report,
                &serde_json::json!({"code": "overlay-gitdir-conflict"})
            )
            .is_some()
        );

        let after = sandbox.cli("doctor --fix --porcelain", 4).json();
        assert!(
            row(
                &after,
                &serde_json::json!({"code": "overlay-gitdir-conflict"})
            )
            .is_some()
        );
        assert!(sandbox.root.join(".overgit/gitdir").is_dir());
        assert!(sandbox.root.join(".overgit/.git").is_dir());
    }

    #[test]
    fn symlinks_at_gitdir_and_legacy_dot_git_are_rejected() {
        for relative in [".overgit/gitdir", ".overgit/.git"] {
            let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
            let outside = sandbox.temporary.path().join("outside-gitdir");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("sentinel"), b"untouched\n").unwrap();
            let target = sandbox.root.join(relative);
            if target.exists() {
                fs::remove_dir_all(&target).unwrap();
            }
            symlink(&outside, &target).unwrap();

            for args in ["status", "doctor", "doctor --fix"] {
                let out = sandbox.cli(args, 1);
                assert!(
                    out.stderr_text().contains("symlink"),
                    "{relative} {args}: {}",
                    out.stderr_text()
                );
            }
            assert_file(&outside, "sentinel", b"untouched\n");
        }
    }

    #[test]
    fn base_clean_protects_gitdir_overlay_including_aliases_and_user_negations() {
        let sandbox =
            Sandbox::new(&[("base.txt", b"base\n"), (".gitignore", b"*.tmp\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");
        write(&sandbox.root, ".overgit/local/keep", b"recovery\n");
        write(&sandbox.root, "junk", b"junk\n");
        write(&sandbox.root, "ignored.tmp", b"ignored\n");
        git_ok(&sandbox.root, "config alias.myclean 'clean -fdx'");

        // Single-force clean (direct, with -e '!/.overgit/', via alias, and -X targeting .overgit/local) preserves .overgit/.
        sandbox.run("base clean -fdx -e '!/.overgit/'");
        assert!(!sandbox.root.join("junk").exists());
        assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");

        write(&sandbox.root, "junk2", b"junk2\n");
        sandbox.run("base myclean");
        assert!(!sandbox.root.join("junk2").exists());
        assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");

        write(&sandbox.root, "ignored.tmp", b"ignored\n");
        sandbox.run("base clean -Xfd -- .overgit/local ignored.tmp");
        assert!(!sandbox.root.join("ignored.tmp").exists());
        assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");
        assert!(sandbox.root.join(".overgit/gitdir").is_dir());

        // Double-force clean is refused before deleting .overgit.
        let rejected = sandbox.reject("base clean -xffd");
        assert!(rejected.stderr_text().contains("could delete .overgit"));
        assert!(sandbox.root.join(".overgit/gitdir").is_dir());
    }

    #[test]
    fn base_clean_handles_dash_dash_exclude_patterns_and_unparsed_x_flags() {
        let sandbox =
            Sandbox::new(&[("base.txt", b"base\n"), (".gitignore", b"*.tmp\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");
        write(&sandbox.root, ".overgit/local/keep", b"recovery\n");
        write(&sandbox.root, "--", b"keep-dashes\n");

        write(&sandbox.root, "junk", b"junk\n");
        write(&sandbox.root, "ignored.tmp", b"ignored\n");
        sandbox.run("base clean --exclude -- -fdx");
        assert!(!sandbox.root.join("junk").exists());
        assert!(!sandbox.root.join("ignored.tmp").exists());
        assert_file(&sandbox.root, "--", b"keep-dashes\n");
        assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");
        assert!(sandbox.root.join(".overgit/gitdir").is_dir());

        write(&sandbox.root, "junk", b"junk\n");
        write(&sandbox.root, "ignored.tmp", b"ignored\n");
        sandbox.run("base clean -fdx -e --");
        assert!(!sandbox.root.join("junk").exists());
        assert!(!sandbox.root.join("ignored.tmp").exists());
        assert_file(&sandbox.root, "--", b"keep-dashes\n");
        assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");

        write(&sandbox.root, "junk", b"junk\n");
        write(&sandbox.root, "ignored.tmp", b"ignored\n");
        sandbox.run("base clean -Xfd -e --");
        assert_file(&sandbox.root, "junk", b"junk\n");
        assert!(!sandbox.root.join("ignored.tmp").exists());
        assert!(!sandbox.root.join("--").exists());
        assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");

        write(&sandbox.root, "--", b"keep-dashes\n");
        write(&sandbox.root, "junk", b"junk\n");
        write(&sandbox.root, "ignored.tmp", b"ignored\n");
        sandbox.run("base clean -fe -- -dx");
        assert!(!sandbox.root.join("junk").exists());
        assert!(!sandbox.root.join("ignored.tmp").exists());
        assert_file(&sandbox.root, "--", b"keep-dashes\n");
        assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");

        write(&sandbox.root, "ignored.tmp", b"ignored\n");
        let rejected = sandbox.reject("base clean -Xfd --unknown-clean-flag");
        assert!(rejected.stderr_text().contains("could delete .overgit"));
        assert_file(&sandbox.root, "ignored.tmp", b"ignored\n");
        assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");
        assert!(sandbox.root.join(".overgit/gitdir").is_dir());
    }

    #[test]
    fn base_stash_refuses_all_without_legacy_dot_git_but_allows_untracked() {
        let sandbox =
            Sandbox::new(&[("base.txt", b"base\n"), (".gitignore", b"*.tmp\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");
        write(&sandbox.root, ".overgit/local/keep", b"recovery\n");
        write(&sandbox.root, "ignored.tmp", b"ignored\n");
        write(&sandbox.root, "untracked.txt", b"untracked\n");
        git_ok(&sandbox.root, "config alias.sa 'stash -a'");

        for args in [
            "base stash -a",
            "base stash --all",
            "base stash push --all",
            "base stash push -a",
            "base stash save -a",
            "base stash save --all",
            "base stash -au",
            "base stash push -ak",
            "base sa",
        ] {
            let rejected = sandbox.reject(args);
            let stderr = rejected.stderr_text();
            assert!(
                stderr.contains("-a") && stderr.contains(".overgit") && stderr.contains("-u"),
                "{args}: {stderr}"
            );
            assert!(sandbox.root.join(".overgit/gitdir").is_dir());
            assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");
            assert_file(&sandbox.root, "ignored.tmp", b"ignored\n");
            assert_file(&sandbox.root, "untracked.txt", b"untracked\n");
            assert!(git_ok(&sandbox.root, "stash list").is_empty(), "{args}");
        }

        sandbox.run("base stash -u");
        assert!(!sandbox.root.join("untracked.txt").exists());
        assert_file(&sandbox.root, "ignored.tmp", b"ignored\n");
        assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");
        assert!(sandbox.root.join(".overgit/gitdir").is_dir());
        sandbox.run("base stash pop");
        assert_file(&sandbox.root, "untracked.txt", b"untracked\n");

        write(&sandbox.root, "base.txt", b"modified\n");
        sandbox.run("base stash push");
        assert_file(&sandbox.root, "base.txt", b"base\n");
        assert_file(&sandbox.root, ".overgit/local/keep", b"recovery\n");
        assert!(!git_ok(&sandbox.root, "stash list").is_empty());
        sandbox.run("base stash pop");
        assert_file(&sandbox.root, "base.txt", b"modified\n");
    }

    #[test]
    fn doctor_fix_in_legacy_main_skips_migration_when_broken_external_worktree_attached() {
        for no_checkout in [false, true] {
            let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
            sandbox.commit_file("owned.txt", b"overlay\n", "own");
            convert_main_to_legacy(&sandbox.root);

            let wt_name = if no_checkout {
                "broken-ext-nocheckout"
            } else {
                "broken-ext"
            };
            let ext_wt = sandbox.temporary.path().join(wt_name);
            git_ok(
                &sandbox.root,
                &["worktree", "add", ext_wt.to_str().unwrap(), "-b", wt_name],
            );
            let mut args = vec!["worktree", "add"];
            if no_checkout {
                args.push("--no-checkout");
            }
            let ext_overgit = ext_wt.join(".overgit");
            args.extend(["-b", "ov-ext", ext_overgit.to_str().unwrap(), "HEAD"]);
            checked(
                command("git", &sandbox.root.join(".overgit/.git")).args(&args),
                0,
            );

            let report = sandbox.cli("doctor --fix --porcelain", 4).json();
            assert!(
                row(
                    &report,
                    &serde_json::json!({"code": "legacy-overlay-gitdir", "fixable": false})
                )
                .is_some(),
                "{report}"
            );
            assert!(sandbox.root.join(".overgit/.git").is_dir());
            assert!(!sandbox.root.join(".overgit/gitdir").exists());
            assert!(ext_overgit.join(".git").is_file());
            assert!(!ext_overgit.join("gitdir").exists());
        }
    }

    #[test]
    fn doctor_fix_migrates_legacy_worktrees_with_relative_paths() {
        for standalone_first in [false, true] {
            let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
            let linked = make_legacy_pair(&sandbox, "relative-linked");
            let main_legacy = sandbox.root.join(".overgit/.git");
            checked(
                command("git", &main_legacy).args(["config", "worktree.useRelativePaths", "true"]),
                0,
            );
            checked(
                command("git", &main_legacy).args([
                    "worktree",
                    "repair",
                    linked.join(".overgit").to_str().unwrap(),
                ]),
                0,
            );
            let wt_entries: Vec<_> = fs::read_dir(main_legacy.join("worktrees"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(wt_entries.len(), 1);
            let admin_gitdir = fs::read_to_string(wt_entries[0].join("gitdir")).unwrap();
            assert!(
                !Path::new(admin_gitdir.trim()).is_absolute(),
                "expected relative admin gitdir, got {admin_gitdir:?}"
            );

            if standalone_first {
                cli_code(&linked, "doctor --fix", 0);
                assert!(linked.join(".overgit/gitdir").is_file());
                assert!(!linked.join(".overgit/.git").exists());
            }

            sandbox.run("doctor --fix");
            assert!(sandbox.root.join(".overgit/gitdir").is_dir());
            assert!(!sandbox.root.join(".overgit/.git").exists());
            assert!(linked.join(".overgit/gitdir").is_file());
            assert!(!linked.join(".overgit/.git").exists());
            assert_not_nested_git_repo(&sandbox.root);
            assert_not_nested_git_repo(&linked);

            cli_code(&linked, "doctor", 0);
            cli_code(&linked, "status", 0);
            write(&linked, "rel.txt", b"relative\n");
            cli_code(&linked, "add rel.txt", 0);
            cli_code(&linked, "commit -m 'relative migrated'", 0);
        }
    }

    #[test]
    fn symlinked_and_non_shell_or_unterminated_hooks_do_not_break_doctor_or_status() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let external_hook = sandbox.temporary.path().join("external-hook.sh");
        fs::write(
            &external_hook,
            b"#!/bin/sh\n# BEGIN overgit managed hook\necho external\n# END overgit managed hook\n",
        )
        .unwrap();
        symlink(
            &external_hook,
            sandbox.root.join(".git/hooks/post-checkout"),
        )
        .unwrap();

        sandbox.write(
            ".git/hooks/post-merge",
            b"#!/usr/bin/env python3\n# BEGIN overgit managed hook\n# END overgit managed hook\nprint('ok')\n",
        );
        sandbox.chmod(".git/hooks/post-merge", 0o755);

        sandbox.write(
            ".git/hooks/post-rewrite",
            b"#!/bin/sh\n# BEGIN overgit managed hook\necho unterminated\n",
        );
        sandbox.chmod(".git/hooks/post-rewrite", 0o755);

        sandbox.run("status");
        assert!(
            sandbox
                .run("doctor --porcelain")
                .json()
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            sandbox
                .run("doctor --fix --porcelain")
                .json()
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            fs::symlink_metadata(sandbox.root.join(".git/hooks/post-checkout"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn doctor_reports_overlay_unavailable_when_config_worktree_is_corrupt() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");
        let linked = sandbox.temporary.path().join("corrupt-linked");
        sandbox.run(&["worktree", "add", linked.to_str().unwrap(), "-b", "corrupt"]);

        let admin_dir = read_linked_admin_dir(&linked);
        fs::remove_file(linked.join(".overgit/manifest.json")).unwrap();
        fs::write(admin_dir.join("config.worktree"), b"[broken\n").unwrap();

        let report = cli_code(&linked, "doctor --porcelain", 4).json();
        assert!(
            row(&report, &serde_json::json!({"code": "overlay-unavailable"})).is_some(),
            "{report}"
        );
    }

    #[test]
    fn worktree_prune_refuses_symlinked_worktrees_dir_without_touching_target() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let outside = sandbox.temporary.path().join("outside-worktrees");
        fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("sentinel");
        fs::write(&sentinel, b"keep\n").unwrap();
        symlink(&outside, sandbox.root.join(".overgit/gitdir/worktrees")).unwrap();

        for args in ["worktree prune --dry-run", "worktree prune"] {
            let out = sandbox.cli(args, 1);
            assert!(
                out.stderr_text().contains("symlink"),
                "{args}: {}",
                out.stderr_text()
            );
        }
        assert_file(&outside, "sentinel", b"keep\n");
    }

    #[test]
    fn worktree_prune_ignores_symlinked_entries_and_gitdirs_while_pruning_stale_unlocked() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");
        let stale = sandbox.temporary.path().join("stale-unlocked");
        sandbox.run(&["worktree", "add", stale.to_str().unwrap(), "-b", "stale"]);
        let stale_admin = read_linked_admin_dir(&stale);
        fs::remove_dir_all(&stale).unwrap();

        let wt_dir = sandbox.root.join(".overgit/gitdir/worktrees");
        let outside_dir = sandbox.temporary.path().join("outside-admin");
        fs::create_dir(&outside_dir).unwrap();
        fs::write(outside_dir.join("sentinel"), b"untouched\n").unwrap();
        let symlink_entry = wt_dir.join("symlink-admin");
        symlink(&outside_dir, &symlink_entry).unwrap();

        let outside_gitdir = sandbox.temporary.path().join("outside-gitdir");
        fs::write(&outside_gitdir, "/nonexistent/dir/.overgit/gitdir\n").unwrap();
        let symlink_gitdir_entry = wt_dir.join("symlink-gitdir");
        fs::create_dir(&symlink_gitdir_entry).unwrap();
        symlink(&outside_gitdir, symlink_gitdir_entry.join("gitdir")).unwrap();

        let out = sandbox.run("worktree prune").stdout_text().into_owned();
        assert!(out.contains("pruned stale overlay worktree"), "{out}");
        assert!(!stale_admin.exists());
        assert!(
            fs::symlink_metadata(&symlink_entry)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(symlink_gitdir_entry.join("gitdir"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_file(&outside_dir, "sentinel", b"untouched\n");
        assert_eq!(
            fs::read_to_string(&outside_gitdir).unwrap(),
            "/nonexistent/dir/.overgit/gitdir\n"
        );
    }

    #[test]
    fn symlinked_locked_file_prevents_pruning_in_prune_and_doctor_fix() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let linked = make_legacy_pair(&sandbox, "dangling-lock");
        let admin_id = PathBuf::from(
            fs::read_to_string(linked.join(".overgit/.git"))
                .unwrap()
                .trim()
                .strip_prefix("gitdir: ")
                .unwrap(),
        )
        .file_name()
        .unwrap()
        .to_owned();
        let admin_dir = sandbox.root.join(".overgit/.git/worktrees").join(&admin_id);
        symlink("/does/not/exist/lock", admin_dir.join("locked")).unwrap();
        fs::remove_dir_all(&linked).unwrap();

        let prune_out = sandbox.run("worktree prune").stdout_text().into_owned();
        assert!(
            prune_out.contains("skipped: locked overlay worktree"),
            "{prune_out}"
        );
        assert!(admin_dir.exists());
        assert!(
            fs::symlink_metadata(admin_dir.join("locked"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let doctor = sandbox.cli("doctor --fix --porcelain", 4).json();
        assert!(
            row(
                &doctor,
                &serde_json::json!({"code": "legacy-overlay-gitdir", "fixable": false})
            )
            .is_some(),
            "{doctor}"
        );
        assert!(sandbox.root.join(".overgit/.git").is_dir());
        assert!(admin_dir.exists());
    }

    #[test]
    fn worktree_prune_and_doctor_never_prune_on_non_not_found_target_error() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let linked = make_legacy_pair(&sandbox, "not-a-dir-linked");
        let admin_id = PathBuf::from(
            fs::read_to_string(linked.join(".overgit/.git"))
                .unwrap()
                .trim()
                .strip_prefix("gitdir: ")
                .unwrap(),
        )
        .file_name()
        .unwrap()
        .to_owned();
        let admin_dir = sandbox.root.join(".overgit/.git/worktrees").join(&admin_id);
        // Replace the linked worktree directory with a regular file so stat("<linked>/.overgit/.git") returns NotADirectory.
        fs::remove_dir_all(&linked).unwrap();
        fs::write(&linked, b"regular file blocking path\n").unwrap();

        let prune_out = sandbox.run("worktree prune").stdout_text().into_owned();
        assert!(
            prune_out.contains("no stale overlay worktrees to prune"),
            "{prune_out}"
        );
        assert!(admin_dir.exists());

        let doctor = sandbox.cli("doctor --fix --porcelain", 4).json();
        assert!(
            row(
                &doctor,
                &serde_json::json!({"code": "legacy-overlay-gitdir", "fixable": false})
            )
            .is_some(),
            "{doctor}"
        );
        assert!(sandbox.root.join(".overgit/.git").is_dir());
        assert!(admin_dir.exists());
    }

    #[test]
    fn worktree_prune_keeps_corrupt_broken_external_and_invalid_entries() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");

        let stale = sandbox.temporary.path().join("stale-only");
        sandbox.run(&["worktree", "add", stale.to_str().unwrap(), "-b", "stale"]);
        let stale_admin = read_linked_admin_dir(&stale);
        fs::remove_dir_all(&stale).unwrap();

        let invalid_wt = sandbox.temporary.path().join("invalid-wt");
        sandbox.run(&["worktree", "add", invalid_wt.to_str().unwrap(), "-b", "inv"]);
        let invalid_admin = read_linked_admin_dir(&invalid_wt);
        fs::write(invalid_wt.join(".overgit/gitdir"), b"not a gitfile\n").unwrap();

        let ext_base = sandbox.temporary.path().join("ext-base");
        git_ok(
            &sandbox.root,
            &["worktree", "add", ext_base.to_str().unwrap(), "-b", "ext"],
        );
        let ext_overgit = ext_base.join(".overgit");
        checked(
            command("git", &sandbox.root.join(".overgit/gitdir")).args([
                "worktree",
                "add",
                "-b",
                "ov-ext",
                ext_overgit.to_str().unwrap(),
                "HEAD",
            ]),
            0,
        );
        let ext_raw = fs::read_to_string(ext_base.join(".overgit/.git")).unwrap();
        let ext_admin = PathBuf::from(ext_raw.trim().strip_prefix("gitdir: ").unwrap());

        let wt_dir = sandbox.root.join(".overgit/gitdir/worktrees");
        let missing_gitdir = wt_dir.join("missing-gitdir");
        fs::create_dir(&missing_gitdir).unwrap();
        let empty_gitdir = wt_dir.join("empty-gitdir");
        fs::create_dir(&empty_gitdir).unwrap();
        fs::write(empty_gitdir.join("gitdir"), b"\n").unwrap();

        let out = sandbox.run("worktree prune").stdout_text().into_owned();
        assert!(out.contains("pruned stale overlay worktree"), "{out}");
        assert!(!stale_admin.exists());
        assert!(invalid_admin.exists());
        assert!(ext_admin.exists());
        assert!(missing_gitdir.exists());
        assert!(empty_gitdir.exists());
    }

    #[test]
    fn legacy_worktree_with_remaining_overgit_dir_is_never_auto_pruned() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let linked = make_legacy_pair(&sandbox, "partial-legacy");
        let admin_id = PathBuf::from(
            fs::read_to_string(linked.join(".overgit/.git"))
                .unwrap()
                .trim()
                .strip_prefix("gitdir: ")
                .unwrap(),
        )
        .file_name()
        .unwrap()
        .to_owned();
        let admin_dir = sandbox.root.join(".overgit/.git/worktrees").join(&admin_id);
        // Delete only the .overgit/.git file while keeping .overgit/ directory and local data intact.
        fs::remove_file(linked.join(".overgit/.git")).unwrap();
        fs::write(linked.join(".overgit/keep-me"), b"data\n").unwrap();

        let prune_out = sandbox.run("worktree prune").stdout_text().into_owned();
        assert!(
            prune_out.contains("no stale overlay worktrees to prune"),
            "{prune_out}"
        );
        assert!(admin_dir.exists());
        assert_file(&linked, ".overgit/keep-me", b"data\n");

        let doctor = sandbox.cli("doctor --fix --porcelain", 4).json();
        assert!(
            row(
                &doctor,
                &serde_json::json!({"code": "legacy-overlay-gitdir", "fixable": false})
            )
            .is_some(),
            "{doctor}"
        );
        assert!(sandbox.root.join(".overgit/.git").is_dir());
        assert!(admin_dir.exists());
        assert_file(&linked, ".overgit/keep-me", b"data\n");
    }

    #[test]
    fn worktree_prune_locking_quiet_mode_and_separator_formatting() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        sandbox.commit_file("owned.txt", b"overlay\n", "own");

        // Quiet mode with no stale worktrees emits empty stdout.
        let quiet_clean = sandbox
            .run("--quiet worktree prune")
            .stdout_text()
            .into_owned();
        assert!(quiet_clean.is_empty(), "{quiet_clean:?}");

        let stale_one = sandbox.temporary.path().join("stale-one");
        sandbox.run(&["worktree", "add", stale_one.to_str().unwrap(), "-b", "s1"]);
        let stale_one_admin = read_linked_admin_dir(&stale_one);
        fs::remove_dir_all(&stale_one).unwrap();

        // Real prune acquires the repo write lock (.git/overgit.lock), while --dry-run does not.
        let lock_file = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(sandbox.root.join(".git/overgit.lock"))
            .unwrap();
        lock_file.try_lock().unwrap();

        let dry_while_locked = sandbox
            .cli("worktree prune --dry-run", 4)
            .stdout_text()
            .into_owned();
        assert!(!dry_while_locked.starts_with('\n'), "{dry_while_locked:?}");
        assert!(
            dry_while_locked.starts_with("info: would prune stale overlay worktree"),
            "{dry_while_locked:?}"
        );

        let prune_while_locked = sandbox.cli("worktree prune", 1);
        assert!(
            prune_while_locked
                .stderr_text()
                .contains("another overgit command holds the repository lock"),
            "{}",
            prune_while_locked.stderr_text()
        );
        assert!(stale_one_admin.exists());
        drop(lock_file);

        // Real prune with no locked entries has no leading blank line.
        let prune_no_locked = sandbox.run("worktree prune").stdout_text().into_owned();
        assert!(!prune_no_locked.starts_with('\n'), "{prune_no_locked:?}");
        assert!(
            prune_no_locked.starts_with("fixed: pruned stale overlay worktree"),
            "{prune_no_locked:?}"
        );
        assert!(!stale_one_admin.exists());

        // Two locked stale worktrees plus one unlocked stale worktree: exact blank-line separators
        // and quiet mode suppresses all output while still reporting exit 4 / pruning.
        let locked_a = sandbox.temporary.path().join("locked-a");
        let locked_b = sandbox.temporary.path().join("locked-b");
        let stale_two = sandbox.temporary.path().join("stale-two");
        sandbox.run(&["worktree", "add", locked_a.to_str().unwrap(), "-b", "la"]);
        sandbox.run(&["worktree", "add", locked_b.to_str().unwrap(), "-b", "lb"]);
        sandbox.run(&["worktree", "add", stale_two.to_str().unwrap(), "-b", "s2"]);
        let stale_two_admin = read_linked_admin_dir(&stale_two);
        sandbox.run(&[
            "git",
            "worktree",
            "lock",
            "--reason",
            "first lock",
            locked_a.join(".overgit/gitdir").to_str().unwrap(),
        ]);
        sandbox.run(&[
            "git",
            "worktree",
            "lock",
            "--reason",
            "second lock",
            locked_b.join(".overgit/gitdir").to_str().unwrap(),
        ]);
        fs::remove_dir_all(&locked_a).unwrap();
        fs::remove_dir_all(&locked_b).unwrap();
        fs::remove_dir_all(&stale_two).unwrap();

        let multi_dry = sandbox
            .cli("worktree prune --dry-run", 4)
            .stdout_text()
            .into_owned();
        assert!(!multi_dry.starts_with('\n'), "{multi_dry:?}");
        let blocks: Vec<&str> = multi_dry.split("\n\n").collect();
        assert_eq!(blocks.len(), 3, "{multi_dry:?}");
        assert!(blocks[0].contains("first lock;"), "{multi_dry:?}");
        assert!(blocks[1].contains("second lock;"), "{multi_dry:?}");
        assert!(
            blocks[2].starts_with("info: would prune stale overlay worktree"),
            "{multi_dry:?}"
        );

        let quiet_dry = sandbox
            .cli("--quiet worktree prune --dry-run", 4)
            .stdout_text()
            .into_owned();
        assert!(quiet_dry.is_empty(), "{quiet_dry:?}");
        assert!(stale_two_admin.exists());

        let quiet_prune = sandbox
            .run("--quiet worktree prune")
            .stdout_text()
            .into_owned();
        assert!(quiet_prune.is_empty(), "{quiet_prune:?}");
        assert!(!stale_two_admin.exists());
    }

    fn read_linked_admin_dir(linked: &Path) -> PathBuf {
        let raw = fs::read_to_string(linked.join(".overgit/gitdir")).unwrap();
        PathBuf::from(raw.trim().strip_prefix("gitdir: ").unwrap())
    }
}
