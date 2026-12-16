mod support;
#[cfg(test)]
mod tests {
    use crate::support::contains_bytes;
    use crate::support::{Pair, cli_code as cli};
    use std::fs;

    #[test]
    fn removal_preserves_pending_pull_and_aborted_recovery_backups() {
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
        let unique = b"unique pending pull resolution\n";
        let file = child.join(".overgit/local/pull/tree/only-copy");
        fs::write(&file, unique).unwrap();
        let remove = ["worktree", "remove", child.to_str().unwrap()];
        cli(&pair.destination, &remove, 1);
        assert_eq!(fs::read(&file).unwrap(), unique);
        cli(&child, "pull --abort", 0);
        let backups = child.join(".overgit/local/backups");
        assert!(contains_bytes(&backups, unique));
        cli(&pair.destination, &remove, 1);
        assert!(contains_bytes(&backups, unique));
        cli(
            &pair.destination,
            &["worktree", "remove", "--force", child.to_str().unwrap()],
            0,
        );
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
}
