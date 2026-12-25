mod support;
#[cfg(test)]
mod tests {
    use crate::support::{Pair, cli_code as cli};
    use std::fs;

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
}
