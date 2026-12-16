mod support;
#[cfg(test)]
mod tests {
    use crate::support::assert_file;
    use crate::support::{Pair, cli_code as cli, git_ok as git};
    use std::fs;
    impl Pair {
        fn diverge(&self) {
            Self::commit(&self.source, b"upstream overlay\n", "upstream");
            Self::commit(&self.destination, b"local overlay\n", "local");
        }
        fn index(&self) -> Vec<u8> {
            fs::read(self.destination.join(".overgit/gitdir/index")).unwrap()
        }
        fn head(&self) -> Vec<u8> {
            cli(&self.destination, "git rev-parse HEAD", 0).stdout
        }
    }
    #[test]
    fn pull_repository_argument_uses_invoking_directory_even_with_global_c() {
        let pair = Pair::new();
        Pair::commit(&pair.source, b"updated\n", "updated");
        cli(
            pair.temporary.path(),
            "-C other pull --ff-only ../base/.overgit/gitdir HEAD",
            0,
        );
        assert_file(&pair.destination, "f", b"updated\n");
    }
    #[test]
    fn conflicted_pull_can_be_resolved_in_persistent_isolation_and_continued() {
        let pair = Pair::new();
        pair.diverge();
        let head = pair.head();
        let index = pair.index();
        cli(&pair.destination, "pull --no-rebase", 3);
        assert_eq!(pair.head(), head);
        assert_eq!(pair.index(), index);
        assert_file(&pair.destination, "f", b"local overlay\n");
        let checkout = pair.destination.join(".overgit/local/pull/tree");
        assert!(
            String::from_utf8_lossy(&fs::read(checkout.join("f")).unwrap()).contains("<<<<<<<")
        );
        cli(&pair.destination, "pull --continue", 3);
        fs::write(checkout.join("f"), b"resolved both versions\n").unwrap();
        cli(&pair.destination, "pull --git add f", 0);
        cli(&pair.destination, "pull --continue", 0);
        assert_file(&pair.destination, "f", b"resolved both versions\n");
        assert!(!pair.destination.join(".overgit/local/pull").exists());
        assert!(git(&pair.destination, &["status", "--porcelain"]).is_empty());
    }
    #[test]
    fn pending_pull_refuses_to_overwrite_original_edits_and_abort_preserves_isolated_edits() {
        let pair = Pair::new();
        pair.diverge();
        let head = pair.head();
        let index = pair.index();
        cli(&pair.destination, "pull --no-rebase", 3);
        let checkout = pair.destination.join(".overgit/local/pull/tree");
        fs::write(checkout.join("f"), b"isolated edited resolution\n").unwrap();
        cli(&pair.destination, "pull --git add f", 0);
        fs::write(pair.destination.join("f"), b"new original edit\n").unwrap();
        cli(&pair.destination, "pull --continue", 1);
        assert_file(&pair.destination, "f", b"new original edit\n");
        assert_eq!(pair.head(), head);
        assert_eq!(pair.index(), index);
        cli(&pair.destination, "pull --abort", 0);
        let backups = fs::read_dir(pair.destination.join(".overgit/local/backups")).unwrap();
        assert!(
            backups
                .map(|entry| entry.unwrap().path())
                .any(|path| fs::read(path.join("tree/f")).ok().as_deref()
                    == Some(b"isolated edited resolution\n"))
        );
        assert_file(&pair.destination, "f", b"new original edit\n");
    }
    #[test]
    fn conflicted_rebase_can_be_continued_without_shared_conflict_files() {
        let pair = Pair::new();
        pair.diverge();
        let head = pair.head();
        cli(&pair.destination, "pull --rebase", 3);
        assert_eq!(pair.head(), head);
        assert_file(&pair.destination, "f", b"local overlay\n");
        let checkout = pair.destination.join(".overgit/local/pull/tree");
        fs::write(checkout.join("f"), b"rebased resolution\n").unwrap();
        cli(&pair.destination, "pull --git add f", 0);
        cli(&pair.destination, "pull --continue", 0);
        assert_file(&pair.destination, "f", b"rebased resolution\n");
        assert!(git(&pair.destination, &["status", "--porcelain"]).is_empty());
        assert!(!pair.destination.join(".overgit/local/pull").exists());
    }
    #[test]
    fn continuation_cannot_install_a_different_isolated_branch() {
        let pair = Pair::new();
        pair.diverge();
        let head = pair.head();
        let index = pair.index();
        cli(&pair.destination, "pull --no-rebase", 3);
        let checkout = pair.destination.join(".overgit/local/pull/tree");
        fs::write(checkout.join("f"), b"resolved\n").unwrap();
        cli(&pair.destination, "pull --git add f", 0);
        cli(&pair.destination, "pull --git commit --no-edit", 0);
        cli(&pair.destination, "pull --git checkout -b other", 0);
        cli(&pair.destination, "pull --continue", 1);
        assert_eq!(pair.head(), head);
        assert_eq!(pair.index(), index);
        assert_file(&pair.destination, "f", b"local overlay\n");
        cli(&pair.destination, "pull --abort", 0);
    }
}
