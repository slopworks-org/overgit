#[cfg(test)]
mod tests {
    use crate::support::assert_file;
    use crate::support::{
        OVERGIT, Pair, cli_code as cli, command, git_ok as git, with_git_wrapper,
    };
    use std::{fs, path::Path};

    #[test]
    fn interrupted_pull_restores_state_and_preserves_current_excludes_without_backups() {
        use std::os::unix::process::ExitStatusExt as _;
        let pair = Pair::new();
        Pair::commit(&pair.source, b"upstream\n", "upstream");
        cli(&pair.destination, "git update-index --split-index", 0);
        git(&pair.destination, "update-index --split-index");
        let killed = with_git_wrapper(
            command(OVERGIT, &pair.destination),
            pair.temporary.path(),
            r#"
case "$*" in *"read-tree "*) "$REAL_GIT" "$@" || exit $?; kill -KILL "$PPID"; exit 0;; esac"#,
        )
        .args(["pull", "--ff-only"])
        .output()
        .unwrap();
        assert_eq!(killed.status.signal(), Some(9));
        assert!(
            pair.destination
                .join(".overgit/local/pull-install.json")
                .exists()
        );
        cli(&pair.destination, "git update-index --no-split-index", 0);
        git(&pair.destination, "update-index --no-split-index");
        remove_shared_indexes(&pair.destination);
        git(
            &pair.destination,
            "update-index --assume-unchanged unrelated",
        );
        git(&pair.destination, "update-index --skip-worktree unrelated");
        assert_eq!(
            git(&pair.destination, &["ls-files", "-v", "unrelated"]),
            b"s unrelated\n"
        );
        let exclude = pair.destination.join(".git/info/exclude");
        let mut rules = fs::read(&exclude).unwrap();
        rules.extend_from_slice(b"\nmanual-protection-after-crash\n");
        fs::write(&exclude, rules).unwrap();
        let lock = pair.destination.join(".git/index.lock");
        fs::write(&lock, b"external lock").unwrap();
        cli(&pair.destination, "pull --abort", 1);
        assert_eq!(
            git(&pair.destination, &["ls-files", "-v", "unrelated"]),
            b"s unrelated\n"
        );
        fs::remove_file(lock).unwrap();
        cli(&pair.destination, "pull --abort", 0);
        cli(&pair.destination, "git ls-files --stage", 0);
        assert_eq!(
            git(&pair.destination, &["ls-files", "-v", "unrelated"]),
            b"s unrelated\n"
        );
        assert!(!pair.destination.join(".overgit/local/backups").exists());
        assert!(
            fs::read_to_string(exclude)
                .unwrap()
                .contains("manual-protection-after-crash")
        );
        assert_file(&pair.destination, "f", b"common overlay\n");
    }

    fn assert_pull_journals_mask_membership(when: &str, releasing: bool) {
        use std::os::unix::process::ExitStatusExt as _;
        let pair = Pair::new();
        let source = &pair.source;
        let dest = &pair.destination;
        cli(source, "rm --pattern '*.mask'", 0);
        cli(source, "commit -m mask", 0);
        if releasing {
            cli(dest, "pull --ff-only", 0);
            cli(source, "untrack --pattern '*.mask'", 0);
            cli(source, "commit -m release", 0);
        }
        let script = r#"
if [ "$GIT_WORK_TREE" = "$DEST" ]; then
    case " $* " in
        *" $WHEN "*)
            if [ ! -e "$ONCE" ]; then
                touch "$ONCE"
                printf 'concurrent base content\n' > "$DEST/late.mask"
                (unset GIT_DIR GIT_WORK_TREE; "$REAL_GIT" add -f -- late.mask && "$REAL_GIT" commit -qm concurrent) || exit $?
                if [ "$RELEASING" = yes ]; then rm "$DEST/late.mask"; fi
            fi ;;
        *" update-ref --stdin "*)
            if [ "$RELEASING" = no ]; then kill -TERM "$PPID"; exit 1; fi ;;
    esac
fi"#;
        let out = with_git_wrapper(command(OVERGIT, dest), pair.temporary.path(), script)
            .env("DEST", dest.canonicalize().unwrap())
            .env("ONCE", pair.temporary.path().join("imported"))
            .env("WHEN", when)
            .env("RELEASING", if releasing { "yes" } else { "no" })
            .args(["pull", "--ff-only"])
            .output()
            .unwrap();
        if releasing {
            crate::support::OutputExt::assert_success(&out);
        } else {
            assert_eq!(out.status.signal(), Some(15));
            cli(dest, "pull --abort", 0);
        }
        crate::support::assert_file(dest, "late.mask", b"concurrent base content\n");
        assert_eq!(git(dest, "ls-files -v -- late.mask"), b"H late.mask\n");
    }

    #[test]
    fn pull_journals_mask_membership_at_fetch_installing() {
        assert_pull_journals_mask_membership("fetch", false);
    }

    #[test]
    fn pull_journals_mask_membership_at_fetch_releasing() {
        assert_pull_journals_mask_membership("fetch", true);
    }

    #[test]
    fn pull_journals_mask_membership_at_read_tree_installing() {
        assert_pull_journals_mask_membership("read-tree", false);
    }

    #[test]
    fn pull_journals_mask_membership_at_read_tree_releasing() {
        assert_pull_journals_mask_membership("read-tree", true);
    }

    #[test]
    fn interrupted_or_failed_pull_continue_rolls_back_and_refuses_second_continue() {
        use crate::support::OutputExt as _;
        use std::os::unix::process::ExitStatusExt as _;

        // Case 1: Crash mid-install during `pull --continue` after `pull-install.json` is written.
        let pair = Pair::new();
        Pair::commit(&pair.source, b"upstream overlay\n", "upstream");
        Pair::commit(&pair.destination, b"local overlay\n", "local");
        let pre_pull_head = cli(&pair.destination, "git rev-parse HEAD", 0).stdout;

        cli(&pair.destination, "pull --no-rebase", 3);
        fs::write(pair.destination.join("f"), b"resolved merge\n").unwrap();

        let killed = with_git_wrapper(
            command(OVERGIT, &pair.destination),
            pair.temporary.path(),
            r#"
case "$*" in *"read-tree "*) "$REAL_GIT" "$@" || exit $?; kill -KILL "$PPID"; exit 0;; esac"#,
        )
        .args(["pull", "--continue"])
        .output()
        .unwrap();
        assert_eq!(killed.status.signal(), Some(9));
        assert!(
            pair.destination
                .join(".overgit/local/pull-install.json")
                .exists()
        );
        assert!(pair.destination.join(".overgit/local/pull.json").exists());

        // Next `pull --continue` must roll back to pre-pull state, clear pull.json, and fail (exit 1).
        let after_crash = cli(&pair.destination, "pull --continue", 1);
        assert!(
            after_crash.stderr_text().contains("rolled back"),
            "{}",
            after_crash.stderr_text()
        );
        assert_eq!(
            cli(&pair.destination, "git rev-parse HEAD", 0).stdout,
            pre_pull_head
        );
        assert_file(&pair.destination, "f", b"local overlay\n");
        assert!(!pair.destination.join(".overgit/local/pull.json").exists());
        assert!(
            !pair
                .destination
                .join(".overgit/local/pull-install.json")
                .exists()
        );

        // A subsequent `pull --continue` must refuse rather than committing pre-pull state.
        let second = cli(&pair.destination, "pull --continue", 1);
        assert!(
            second.stderr_text().contains("no pull is in progress"),
            "{}",
            second.stderr_text()
        );
        assert_eq!(
            cli(&pair.destination, "git rev-parse HEAD", 0).stdout,
            pre_pull_head
        );

        // Case 2: Failure during `publish_commit` on `pull --continue` (simulated via update-ref failure).
        cli(&pair.destination, "pull --no-rebase", 3);
        fs::write(pair.destination.join("f"), b"resolved merge 2\n").unwrap();
        let failed = with_git_wrapper(
            command(OVERGIT, &pair.destination),
            pair.temporary.path(),
            r#"
case " $* " in *" update-ref --stdin "*)
    if [ ! -e "$ONCE" ]; then
        touch "$ONCE"
        while IFS= read -r line; do
            case "$line" in
                start) printf 'start: ok\n' ;;
                prepare) printf 'prepare: ok\n' ;;
                commit) echo "simulated ref commit failure" >&2; exit 1 ;;
            esac
        done
        exit 1
    fi ;;
esac"#,
        )
        .env("ONCE", pair.temporary.path().join("fail-once"))
        .args(["pull", "--continue"])
        .output()
        .unwrap();
        assert_eq!(failed.status.code(), Some(1), "{}", failed.stderr_text());
        assert_eq!(
            cli(&pair.destination, "git rev-parse HEAD", 0).stdout,
            pre_pull_head
        );
        assert_file(&pair.destination, "f", b"local overlay\n");
        assert!(!pair.destination.join(".overgit/local/pull.json").exists());
        assert!(
            !pair
                .destination
                .join(".overgit/local/pull-install.json")
                .exists()
        );
        let after_fail = cli(&pair.destination, "pull --continue", 1);
        assert!(
            after_fail.stderr_text().contains("no pull is in progress"),
            "{}",
            after_fail.stderr_text()
        );
        assert_eq!(
            cli(&pair.destination, "git rev-parse HEAD", 0).stdout,
            pre_pull_head
        );
    }

    fn remove_shared_indexes(root: &Path) {
        for directory in [".git", ".overgit/gitdir"] {
            for entry in fs::read_dir(root.join(directory)).unwrap() {
                let entry = entry.unwrap();
                if entry
                    .file_name()
                    .to_str()
                    .unwrap()
                    .starts_with("sharedindex.")
                {
                    fs::remove_file(entry.path()).unwrap();
                }
            }
        }
    }
}
