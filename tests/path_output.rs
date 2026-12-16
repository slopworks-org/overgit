mod support;
#[cfg(test)]
mod tests {
    use crate::support::assert_file;
    use std::{fs, path::Path};

    fn run(root: &Path, program: &str, args: &[&str]) {
        crate::support::checked(crate::support::command(program, root).args(args), 0);
    }

    #[test]
    fn trailing_newline_root_never_retargets_a_sibling_repository() {
        let temporary = tempfile::tempdir().unwrap();
        let sibling = temporary.path().join("repo");
        let root = temporary.path().join("repo\n\n");
        for directory in [&sibling, &root] {
            fs::create_dir(directory).unwrap();
            run(directory, "git", &["init", "--initial-branch=main"]);
            fs::write(directory.join("tracked"), b"base\n").unwrap();
            run(directory, "git", &["add", "tracked"]);
            run(directory, "git", &["commit", "-m", "base"]);
        }
        let original_index = fs::read(sibling.join(".git/index")).unwrap();
        let original_exclude = fs::read(sibling.join(".git/info/exclude")).unwrap();
        let binary = env!("CARGO_BIN_EXE_overgit");
        run(&root, binary, &["init"]);
        assert!(root.join(".overgit/gitdir").is_dir());
        assert!(!sibling.join(".overgit").exists());
        fs::write(root.join("tracked"), b"overlay\n").unwrap();
        run(&root, binary, &["add", "tracked"]);
        run(&root, binary, &["detach"]);
        assert_file(&root, "tracked", b"base\n");
        run(&root, binary, &["attach"]);
        assert_file(&root, "tracked", b"overlay\n");
        fs::write(root.join("private"), b"private\n").unwrap();
        run(&root, binary, &["add", "private"]);
        run(&root, binary, &["commit", "-m", "overlay"]);
        run(&root, "git", &["config", "core.hooksPath", "hooks\n"]);
        run(&root, binary, &["hooks", "install"]);
        fs::remove_file(root.join("private")).unwrap();
        run(&root, "git", &["checkout", "-b", "next"]);
        assert_file(&root, "private", b"private\n");
        let linked = temporary.path().join("linked\n");
        run(
            &root,
            binary,
            &["worktree", "add", linked.to_str().unwrap(), "-b", "linked"],
        );
        run(&linked, binary, &["hooks", "install"]);
        fs::remove_file(linked.join("private")).unwrap();
        run(&linked, "git", &["checkout", "-b", "linked-next"]);
        assert_file(&linked, "private", b"private\n");
        assert_file(&sibling, "tracked", b"base\n");
        assert_eq!(
            fs::read(sibling.join(".git/index")).unwrap(),
            original_index
        );
        assert_eq!(
            fs::read(sibling.join(".git/info/exclude")).unwrap(),
            original_exclude
        );
    }
}
