#[cfg(test)]
mod tests {
    use crate::support::OutputExt as _;
    use crate::support::{Sandbox, checked};
    use std::fs;

    const COUNT_UPDATES: &str = r#"
if [ -z "$GIT_DIR" ]; then
    case "$*" in *update-index*) echo "$*" >> "$TEST_LOG" ;; esac
fi"#;
    const FAIL_ONCE: &str = r#"
if [ -z "$GIT_DIR" ] && [ ! -e "$TEST_MARKER" ]; then
    case "$*" in *update-index*)
        : > "$TEST_MARKER"
        echo "fatal: Unable to create '$PWD/.git/index.lock': File exists." >&2
        exit 128 ;;
    esac
fi"#;

    #[test]
    fn batched_base_index_updates_handle_many_files_and_special_names() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let mut names: Vec<String> = (0..18).map(|i| format!("file_{i:02}.txt")).collect();
        names.push("with space.txt".into());
        names.push("-leading-dash.txt".into());
        for name in &names {
            sandbox.write(name, b"base\n");
        }
        sandbox.commit_base(&["--all"], "many files");
        for name in &names {
            sandbox.write(name, b"overlay\n");
        }
        let mut add_args = vec!["add", "--"];
        add_args.extend(names.iter().map(String::as_str));
        sandbox.cli(&add_args, 0);
        sandbox.run("commit -m 'own many'");

        let log = sandbox.temporary.path().join("update-index.log");
        for (action, flag) in [("detach", 'H'), ("attach", 'S')] {
            fs::write(&log, b"").unwrap();
            checked(
                sandbox
                    .wrapped_cli(COUNT_UPDATES)
                    .env("TEST_LOG", &log)
                    .arg(action),
                0,
            );
            let calls = fs::read_to_string(&log).unwrap();
            assert_eq!(
                calls.lines().count(),
                1,
                "{action} should batch updates: {calls}"
            );
            let flags = String::from_utf8(sandbox.git("ls-files -v")).unwrap();
            for name in &names {
                assert!(
                    flags.lines().any(|line| line == format!("{flag} {name}")),
                    "{action}: {flags}"
                );
            }
        }
    }

    #[test]
    fn transient_base_index_lock_contention_is_retried() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own_file("f", b"overlay\n");
        sandbox.run("commit -m 'own f'");

        let marker = sandbox.temporary.path().join("failed-once");
        checked(
            sandbox
                .wrapped_cli(FAIL_ONCE)
                .env("TEST_MARKER", &marker)
                .arg("detach"),
            0,
        );
        assert!(marker.exists());
        assert!(sandbox.root.join(".overgit/local/detached.json").exists());
        sandbox.assert_file("f", b"base\n");
    }

    #[test]
    fn transient_index_lock_retries_even_when_large_stdin_hits_broken_pipe() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let d = "a".repeat(220);
        // 130 3-level long paths (~675 B each) => ~85.8 KiB NUL-delimited stdin (> 64 KiB pipe buffer).
        let names: Vec<String> = (0..130)
            .map(|i| format!("{d}/{d}/{d}/file_{i:03}.txt"))
            .collect();
        let total_stdin_bytes: usize = names.iter().map(|n| n.len() + 1).sum();
        assert!(
            total_stdin_bytes > 80 * 1024,
            "expected > 80 KiB stdin to guarantee BrokenPipe, got {total_stdin_bytes}"
        );
        for name in &names {
            sandbox.write(name, b"b\n");
        }
        sandbox.commit_base(&["--all"], "many long paths");
        sandbox.run(&["rm", &d]);
        sandbox.run("commit -m 'hide long dir'");

        let marker = sandbox.temporary.path().join("failed-once-large");
        checked(
            sandbox
                .wrapped_cli(FAIL_ONCE)
                .env("TEST_MARKER", &marker)
                .arg("detach"),
            0,
        );
        assert!(marker.exists());
        assert!(sandbox.root.join(".overgit/local/detached.json").exists());
    }

    #[test]
    fn detach_allows_pristine_base_whiteout_and_rejects_modified_whiteout() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.run("rm f");
        sandbox.run("commit -m 'hide f'");

        // Recreate exact base bytes on disk for a whiteout path.
        sandbox.write("f", b"base\n");
        sandbox.run("detach");
        sandbox.assert_file("f", b"base\n");

        sandbox.run("attach");
        assert!(!sandbox.root.join("f").exists());

        // Unexpected modified content still requires --force and creates no backups.
        sandbox.write("f", b"unsaved draft\n");
        let rejected = sandbox.cli("detach", 1);
        assert!(
            rejected.stderr_text().contains("uncommitted changes"),
            "stderr: {}",
            rejected.stderr_text()
        );
        sandbox.run("detach --force");
        sandbox.assert_file("f", b"base\n");
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
    }
}
