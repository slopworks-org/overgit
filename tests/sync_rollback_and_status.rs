mod support;
#[cfg(test)]
mod tests {
    use crate::support::{OutputExt as _, Sandbox};
    use serde_json::Value;
    use std::fs;

    #[test]
    fn sync_recovers_from_a_locked_base_or_overlay_index() {
        for overlay in [false, true] {
            let sandbox = Sandbox::new(&[("f", b"a\nb\nc\n")]).initialized();
            sandbox.commit_file("f", b"ours\nb\nc\n", "own f");
            sandbox.upstream(&[("f", Some(b"a\nb\ntheirs\n"))]);
            let lock = if overlay {
                ".overgit/gitdir/index.lock"
            } else {
                sandbox.git("update-index --no-skip-worktree f");
                ".git/index.lock"
            };
            sandbox.write(lock, b"stale index lock\n");
            let failed = sandbox.cli("sync", 1);
            let error = failed.stderr_text();
            fs::remove_file(sandbox.root.join(lock)).unwrap();
            if overlay {
                assert!(error.contains("sync --abort"), "{error}");
                sandbox.run("sync --abort");
                sandbox.assert_file("f", b"ours\nb\nc\n");
            } else {
                assert!(
                    error.contains("rollback") || error.contains("rolled back"),
                    "{error}"
                );
                assert!(
                    !failed.stdout_text().contains("sync aborted"),
                    "internal sync rollback should not print 'sync aborted' to stdout: {}",
                    failed.stdout_text()
                );
                if sandbox.root.join(".overgit/local/sync.json").exists() {
                    sandbox.run("sync --abort");
                }
            }
            assert!(!sandbox.root.join(".overgit/local/sync.json").exists());
            sandbox.run("sync");
            sandbox.assert_file("f", b"ours\nb\ntheirs\n");
        }
    }

    #[test]
    fn interrupted_sync_reports_abort_guidance_in_commands_and_status() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own_file("f", b"ours\n");
        sandbox.run("detach");
        sandbox.write("f", b"theirs\n");
        sandbox.commit_base(&["f"], "upstream");
        sandbox.run("attach");
        sandbox.cli("sync", 3);

        let sync_path = sandbox.root.join(".overgit/local/sync.json");
        let mut state: Value = serde_json::from_slice(&fs::read(&sync_path).unwrap()).unwrap();
        state["completed"] = Value::Bool(false);
        state["pending"] = serde_json::json!({});
        fs::write(&sync_path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

        let retry = sandbox.cli("sync", 1);
        let retry_err = retry.stderr_text();
        assert!(
            retry_err.contains("sync was interrupted")
                && retry_err.contains("overgit sync --abort"),
            "unexpected sync error: {retry_err}"
        );
        assert!(!retry_err.contains("resolve and continue"));

        let status = sandbox.run("status");
        let status_out = status.stdout_text();
        assert!(
            status_out.contains("sync was interrupted")
                && status_out.contains("overgit sync --abort"),
            "unexpected status output:\n{status_out}"
        );
        assert!(
            !status_out.contains("info sync-in-progress"),
            "interrupted sync should not emit contradictory sync-in-progress info:\n{status_out}"
        );
        assert!(
            !status_out.contains("warning: sync-interrupted "),
            "human status should not duplicate sync-interrupted below header:\n{status_out}"
        );

        let short_out = sandbox.run("status --short").stdout_text().into_owned();
        assert!(
            short_out.contains("sync-interrupted"),
            "status --short should report sync-interrupted:\n{short_out}"
        );
        let porcelain = sandbox.run("status --porcelain").json();
        assert!(
            porcelain["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().is_some_and(|s| s.contains("sync-interrupted"))),
            "status --porcelain warnings should include sync-interrupted: {porcelain}"
        );

        sandbox.run("sync --abort");
        assert!(!sync_path.exists());

        // Active (non-interrupted) sync should mention `overgit resolve`, not `resolve and continue`.
        sandbox.cli("sync", 3);
        let blocked = sandbox.cli("commit -m blocked", 1);
        let blocked_err = blocked
            .stderr_text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            blocked_err.contains("overgit resolve") && blocked_err.contains("overgit sync --abort"),
            "unexpected pending-sync error: {blocked_err}"
        );
        assert!(!blocked_err.contains("resolve and continue"));
        sandbox.run("sync --abort");
    }

    #[test]
    fn status_summarizes_pull_blocked_without_duplicate_warnings() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let remote = sandbox.bare_remote("remote.git");
        let names: Vec<String> = (0..15).map(|i| format!("doc_{i:02}.md")).collect();
        for name in &names {
            sandbox.write(name, b"v1\n");
        }
        sandbox.commit_base(&["--all"], "add docs");
        sandbox.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
        sandbox.git("push -u origin main");

        let mut rm_args = vec!["rm"];
        rm_args.extend(names.iter().map(String::as_str));
        sandbox.cli(&rm_args, 0);
        sandbox.run("commit -m 'hide docs'");

        let writer = sandbox.temporary.path().join("writer");
        let clone = sandbox
            .command("git")
            .args(["clone", remote.to_str().unwrap(), writer.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(clone.status.success());
        for name in &names {
            fs::write(writer.join(name), b"v2\n").unwrap();
        }
        let commit = sandbox
            .command("git")
            .current_dir(&writer)
            .args(["commit", "-am", "update docs"])
            .output()
            .unwrap();
        assert!(commit.status.success());
        let push = sandbox
            .command("git")
            .current_dir(&writer)
            .args(["push"])
            .output()
            .unwrap();
        assert!(push.status.success());

        sandbox.git("fetch origin");

        let status = sandbox.run("status");
        let text = status.stdout_text();
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("base upstream touches owned path "))
                .count(),
            10,
            "expected at most 10 pull_blocked lines in:\n{text}"
        );
        assert!(
            text.contains("... and 5 more owned paths touched by base upstream"),
            "expected summary line in:\n{text}"
        );
        assert!(
            !text.contains("warning base-pull-owned"),
            "duplicate base-pull-owned warnings should be omitted:\n{text}"
        );

        let porcelain = sandbox.run("status --porcelain").json();
        assert_eq!(porcelain["pull_blocked"].as_array().unwrap().len(), 15);
        assert_eq!(
            porcelain["problems"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|problem| problem["code"] == "base-pull-owned")
                .count(),
            15
        );
    }
}
