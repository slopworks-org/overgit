#[cfg(test)]
mod tests {
    use crate::support::{
        OVERGIT, OutputExt as _, Pair, Sandbox, assert_file, cli_code as cli, command, git_ok,
        write,
    };
    use std::{
        fs,
        os::unix::fs::{PermissionsExt as _, symlink},
        path::PathBuf,
        thread,
        time::{Duration, Instant},
    };

    fn hold_repo_lock(root: &std::path::Path) -> fs::File {
        let file = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(".git/overgit.lock"))
            .unwrap();
        file.try_lock().unwrap();
        file
    }

    fn setup_overlay_repo() -> Sandbox {
        let sandbox =
            Sandbox::new(&[("shared.txt", b"base\n"), ("hidden.txt", b"secret\n")]).initialized();
        sandbox.own_file("only.txt", b"overlay only\n");
        sandbox.own_file("shared.txt", b"overlay override\n");
        sandbox.run("rm hidden.txt");
        sandbox.run("commit -m 'setup overlay'");
        sandbox
    }

    fn assert_worktree_clean(path: &std::path::Path) {
        assert_file(path, "only.txt", b"overlay only\n");
        assert_file(path, "shared.txt", b"overlay override\n");
        assert!(!path.join("hidden.txt").exists(), "{}", path.display());
        assert!(
            git_ok(path, "status --porcelain=v1 --untracked-files=all").is_empty(),
            "dirty base status in {}",
            path.display()
        );
        cli(path, "doctor", 0);
    }

    #[test]
    fn removal_refuses_pending_pull_and_ignores_legacy_backups() {
        let pair = Pair::new();
        let child = pair.temporary.path().join("child");
        cli(
            &pair.destination,
            &["worktree", "add", child.to_str().unwrap(), "-b", "topic"],
            0,
        );
        Pair::commit(&pair.source, b"upstream\n", "upstream");
        Pair::commit(&child, b"local\n", "local");
        cli(
            &child,
            &[
                "pull",
                "--no-rebase",
                pair.source.join(".overgit/gitdir").to_str().unwrap(),
                "HEAD",
            ],
            3,
        );
        assert!(child.join(".overgit/local/pull.json").exists());
        let remove = ["worktree", "remove", child.to_str().unwrap()];
        cli(&pair.destination, &remove, 1);
        assert!(child.exists());
        cli(&child, "pull --abort", 0);
        assert!(!child.join(".overgit/local/backups").exists());
        // Legacy backups directories never block worktree removal.
        fs::create_dir_all(child.join(".overgit/local/backups/old")).unwrap();
        fs::write(
            child.join(".overgit/local/backups/old/content"),
            b"legacy\n",
        )
        .unwrap();
        cli(&pair.destination, &remove, 0);
        assert!(!child.exists());
    }
    #[test]
    fn removal_refuses_an_interrupted_mutation_even_with_clean_indexes() {
        let pair = Pair::new();
        let child = pair.temporary.path().join("child");
        cli(
            &pair.destination,
            &["worktree", "add", child.to_str().unwrap(), "-b", "topic"],
            0,
        );
        let journal = child.join(".overgit/local/mutation.json");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        fs::write(&journal, b"interrupted journal bytes").unwrap();
        cli(
            &pair.destination,
            &["worktree", "remove", child.to_str().unwrap()],
            1,
        );
        assert_eq!(fs::read(&journal).unwrap(), b"interrupted journal bytes");
    }

    #[test]
    fn parallel_worktree_add_and_remove_succeed_with_clean_state() {
        let sandbox = setup_overlay_repo();
        let count = 6;
        let targets: Vec<(PathBuf, String)> = (0..count)
            .map(|i| {
                (
                    sandbox.temporary.path().join(format!("wt-{i}")),
                    format!("topic-{i}"),
                )
            })
            .collect();

        let add_results: Vec<_> = thread::scope(|scope| {
            let handles: Vec<_> = targets
                .iter()
                .map(|(path, branch)| {
                    let root = &sandbox.root;
                    scope.spawn(move || {
                        command(OVERGIT, root)
                            .args(["worktree", "add", path.to_str().unwrap(), "-b", branch])
                            .output()
                            .unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        for (i, output) in add_results.iter().enumerate() {
            assert_eq!(
                output.status.code(),
                Some(0),
                "wt-{i} add failed:\nstdout: {}\nstderr: {}",
                output.stdout_text(),
                output.stderr_text()
            );
        }

        let exclude = fs::read_to_string(sandbox.root.join(".git/info/exclude")).unwrap();
        assert!(
            exclude.lines().any(|line| line == "/.overgit/"),
            "{exclude}"
        );
        assert!(exclude.lines().any(|line| line == "/only.txt"), "{exclude}");
        for (path, _) in &targets {
            assert_worktree_clean(path);
        }

        let remove_results: Vec<_> = thread::scope(|scope| {
            let handles: Vec<_> = targets
                .iter()
                .map(|(path, _)| {
                    let root = &sandbox.root;
                    scope.spawn(move || {
                        command(OVERGIT, root)
                            .args(["worktree", "remove", path.to_str().unwrap()])
                            .output()
                            .unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        for (i, output) in remove_results.iter().enumerate() {
            assert_eq!(
                output.status.code(),
                Some(0),
                "wt-{i} remove failed:\nstdout: {}\nstderr: {}",
                output.stdout_text(),
                output.stderr_text()
            );
            assert!(!targets[i].0.exists(), "wt-{i} still exists");
        }

        let exclude_after = fs::read_to_string(sandbox.root.join(".git/info/exclude")).unwrap();
        assert!(
            exclude_after.lines().any(|line| line == "/.overgit/"),
            "{exclude_after}"
        );
        assert!(
            exclude_after.lines().any(|line| line == "/only.txt"),
            "{exclude_after}"
        );
        assert_worktree_clean(&sandbox.root);
    }

    #[test]
    fn parallel_worktree_add_from_remote_tracking_ref_succeeds() {
        let sandbox = setup_overlay_repo();
        let origin = sandbox.temporary.path().join("origin.git");
        command("git", sandbox.temporary.path())
            .args(["init", "--bare", origin.to_str().unwrap()])
            .output()
            .unwrap()
            .assert_success();
        sandbox.git(&["remote", "add", "origin", origin.to_str().unwrap()]);
        sandbox.git(&["push", "-u", "origin", "main"]);

        let targets: Vec<(PathBuf, String)> = (0..6)
            .map(|i| {
                (
                    sandbox.temporary.path().join(format!("track-{i}")),
                    format!("track-{i}"),
                )
            })
            .collect();

        let results: Vec<_> = thread::scope(|scope| {
            let handles: Vec<_> = targets
                .iter()
                .map(|(path, branch)| {
                    let root = &sandbox.root;
                    scope.spawn(move || {
                        command(OVERGIT, root)
                            .args([
                                "worktree",
                                "add",
                                path.to_str().unwrap(),
                                "-b",
                                branch,
                                "origin/main",
                            ])
                            .output()
                            .unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let exclude = fs::read_to_string(sandbox.root.join(".git/info/exclude")).unwrap();
        assert!(
            exclude.lines().any(|line| line == "/.overgit/"),
            "{exclude}"
        );
        assert!(exclude.lines().any(|line| line == "/only.txt"), "{exclude}");
        for (i, output) in results.iter().enumerate() {
            assert_eq!(
                output.status.code(),
                Some(0),
                "track-{i} add failed:\nstdout: {}\nstderr: {}",
                output.stdout_text(),
                output.stderr_text()
            );
            let (path, branch) = &targets[i];
            let remote = String::from_utf8(git_ok(
                path,
                &["config", "--get", &format!("branch.{branch}.remote")],
            ))
            .unwrap();
            let merge = String::from_utf8(git_ok(
                path,
                &["config", "--get", &format!("branch.{branch}.merge")],
            ))
            .unwrap();
            assert_eq!(remote.trim(), "origin");
            assert_eq!(merge.trim(), "refs/heads/main");
            assert_worktree_clean(path);
        }
    }

    #[test]
    fn reentrant_commands_fail_fast_under_default_timeout() {
        let sandbox = setup_overlay_repo();
        let assert_fast_lock_fail = |cmd: &mut std::process::Command, expect_success: bool| {
            let start = Instant::now();
            let out = cmd.output().unwrap();
            assert_eq!(
                out.status.success(),
                expect_success,
                "{}",
                out.stderr_text()
            );
            assert!(
                out.stderr_text()
                    .contains("another overgit command holds the repository lock"),
                "{}",
                out.stderr_text()
            );
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "re-entrant command waited too long: {:?}",
                start.elapsed()
            );
        };

        // 1. Legacy post-checkout hook unsetting OVERGIT_SKIP_HOOKS during `overgit base checkout`.
        let post_checkout = sandbox.root.join(".git/hooks/post-checkout");
        write(
            &sandbox.root,
            ".git/hooks/post-checkout",
            b"#!/bin/sh\nunset OVERGIT_SKIP_HOOKS\n\"$TEST_OVERGIT\" attach\nexit 0\n",
        );
        fs::set_permissions(&post_checkout, fs::Permissions::from_mode(0o755)).unwrap();
        assert_fast_lock_fail(
            command(OVERGIT, &sandbox.root)
                .env("TEST_OVERGIT", OVERGIT)
                .args(["base", "checkout", "-b", "reenter-base"]),
            true,
        );
        fs::remove_file(&post_checkout).unwrap();

        // 2. Overlay pre-commit hook calling `overgit attach` during `overgit commit`.
        let pre_commit = sandbox.root.join(".overgit/gitdir/hooks/pre-commit");
        write(
            &sandbox.root,
            ".overgit/gitdir/hooks/pre-commit",
            b"#!/bin/sh\n\"$TEST_OVERGIT\" attach\n",
        );
        fs::set_permissions(&pre_commit, fs::Permissions::from_mode(0o755)).unwrap();
        sandbox.own_file("only.txt", b"changed\n");
        assert_fast_lock_fail(
            command(OVERGIT, &sandbox.root)
                .env("TEST_OVERGIT", OVERGIT)
                .args(["commit", "-m", "reenter"]),
            false,
        );
        fs::remove_file(&pre_commit).unwrap();

        // 3. `overgit git` shell alias re-entering `overgit attach`.
        assert_fast_lock_fail(
            command(OVERGIT, &sandbox.root)
                .env("TEST_OVERGIT", OVERGIT)
                .args([
                    "git",
                    "-c",
                    "alias.reenter=!\"$TEST_OVERGIT\" attach",
                    "reenter",
                ]),
            false,
        );

        // 4. Symlinked OVERGIT_LOCK_COMMON exercises canonical path fallback.
        let symlink_git = sandbox.temporary.path().join("git-link");
        symlink(sandbox.root.join(".git"), &symlink_git).unwrap();
        let lock = hold_repo_lock(&sandbox.root);
        assert_fast_lock_fail(
            command(OVERGIT, &sandbox.root)
                .env("OVERGIT_LOCK_COMMON", &symlink_git)
                .arg("attach"),
            false,
        );
        drop(lock);
    }

    #[test]
    fn commands_wait_for_released_lock_and_fail_after_timeout() {
        let sandbox = setup_overlay_repo();

        // Wait and succeed for worktree add when lock clears after ~150ms.
        let child = sandbox.temporary.path().join("waited-wt");
        let lock = hold_repo_lock(&sandbox.root);
        let root = sandbox.root.clone();
        let child_clone = child.clone();
        let waiter = thread::spawn(move || {
            command(OVERGIT, &root)
                .args([
                    "worktree",
                    "add",
                    child_clone.to_str().unwrap(),
                    "-b",
                    "waited",
                ])
                .output()
                .unwrap()
        });
        thread::sleep(Duration::from_millis(150));
        drop(lock);
        let output = waiter.join().unwrap();
        output.assert_success();
        assert_worktree_clean(&child);

        // Wait and succeed for attach when lock clears after ~150ms.
        sandbox.run("detach");
        let lock = hold_repo_lock(&sandbox.root);
        let root = sandbox.root.clone();
        let waiter = thread::spawn(move || command(OVERGIT, &root).arg("attach").output().unwrap());
        thread::sleep(Duration::from_millis(150));
        drop(lock);
        let output = waiter.join().unwrap();
        output.assert_success();
        assert_worktree_clean(&sandbox.root);

        // Timeout cleanly with exact message when lock remains held.
        let lock = hold_repo_lock(&sandbox.root);
        let start = Instant::now();
        let timed_out = command(OVERGIT, &sandbox.root)
            .env("OVERGIT_TEST_LOCK_TIMEOUT_MS", "100")
            .arg("attach")
            .output()
            .unwrap();
        assert_eq!(timed_out.status.code(), Some(1));
        assert!(
            timed_out
                .stderr_text()
                .contains("another overgit command holds the repository lock"),
            "{}",
            timed_out.stderr_text()
        );
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(100) && elapsed < Duration::from_secs(5),
            "timeout duration out of expected bounds: {elapsed:?}"
        );

        let start = Instant::now();
        let fail_fast = command(OVERGIT, &sandbox.root)
            .env("OVERGIT_TEST_LOCK_TIMEOUT_MS", "0")
            .arg("attach")
            .output()
            .unwrap();
        assert_eq!(fail_fast.status.code(), Some(1));
        assert!(
            fail_fast
                .stderr_text()
                .contains("another overgit command holds the repository lock"),
            "{}",
            fail_fast.stderr_text()
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "fail-fast timeout took too long: {:?}",
            start.elapsed()
        );
        drop(lock);
    }

    #[test]
    fn parallel_post_checkout_hooks_attach_all_detached_worktrees() {
        let sandbox = setup_overlay_repo();
        sandbox.run("hooks install");

        let worktrees: Vec<PathBuf> = (0..4)
            .map(|i| {
                let path = sandbox.temporary.path().join(format!("hook-wt-{i}"));
                let branch = format!("hook-{i}");
                sandbox.run(&["worktree", "add", path.to_str().unwrap(), "-b", &branch]);
                cli(&path, "detach", 0);
                assert!(path.join(".overgit/local/detached.json").exists());
                path
            })
            .collect();

        let results: Vec<_> = thread::scope(|scope| {
            let handles: Vec<_> = worktrees
                .iter()
                .enumerate()
                .map(|(i, path)| {
                    scope.spawn(move || {
                        let branch = format!("checked-{i}");
                        command("git", path)
                            .args(["checkout", "-b", &branch])
                            .output()
                            .unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        for (i, output) in results.iter().enumerate() {
            assert_eq!(
                output.status.code(),
                Some(0),
                "hook-wt-{i} checkout failed:\nstdout: {}\nstderr: {}",
                output.stdout_text(),
                output.stderr_text()
            );
            assert!(
                !worktrees[i].join(".overgit/local/detached.json").exists(),
                "hook-wt-{i} stayed detached after post-checkout hook"
            );
            assert_worktree_clean(&worktrees[i]);
        }
    }
}
