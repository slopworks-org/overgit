mod support;
#[cfg(test)]
mod tests {
    use crate::support::Sandbox;
    use crate::support::assert_file;
    use std::{fs, os::unix::fs::symlink, path::PathBuf};

    #[test]
    fn root_pointing_leaf_symlink_is_owned_and_removed_as_one_file() {
        let sandbox = Sandbox::new(&[("victim", b"pristine base\n")])
            .without_transports()
            .initialized();
        symlink(".", sandbox.root.join("again")).unwrap();
        sandbox.run("add again");
        assert_eq!(sandbox.run("list --porcelain").stdout, b"add\tagain\0");
        assert_eq!(
            fs::read_link(sandbox.root.join("again")).unwrap(),
            PathBuf::from(".")
        );
        sandbox.run("rm again");
        assert!(sandbox.run("list --porcelain").stdout.is_empty());
        sandbox.assert_file("victim", b"pristine base\n");
        assert!(
            sandbox
                .git("status --porcelain --untracked-files=all")
                .is_empty()
        );
    }

    #[test]
    fn symlink_before_parent_component_cannot_retarget_an_in_root_victim() {
        let sandbox = Sandbox::new(&[("victim", b"pristine base\n")])
            .without_transports()
            .initialized();
        let outside = sandbox.temporary.path().join("outside");
        fs::create_dir_all(outside.join("nested")).unwrap();
        fs::write(outside.join("victim"), b"outside bytes\n").unwrap();
        symlink(outside.join("nested"), sandbox.root.join("link")).unwrap();
        sandbox.cli("add link/../victim", 1);
        sandbox.cli("rm link/../victim", 1);
        assert!(sandbox.run("list --porcelain").stdout.is_empty());
        sandbox.assert_file("victim", b"pristine base\n");
        assert_file(&outside, "victim", b"outside bytes\n");
        assert!(sandbox.git("diff --cached --name-only").is_empty());
    }

    #[test]
    fn removing_an_uncommitted_add_refuses_dirty_edits_and_force_removes_without_backups() {
        for (command, missing) in [
            ("rm secret", false),
            ("rm secret", true),
            ("untrack secret", true),
        ] {
            let sandbox = Sandbox::new(&[("victim", b"pristine base\n")])
                .without_transports()
                .initialized();
            sandbox.own_file("secret", b"staged content\n");
            if missing {
                fs::remove_file(sandbox.root.join("secret")).unwrap();
                sandbox.run(command);
            } else {
                sandbox.write("secret", b"unsaved dirty edit\n");
                sandbox.cli(command, 1);
                sandbox.assert_file("secret", b"unsaved dirty edit\n");
                sandbox.run(format!("{command} --force").as_str());
            }
            assert!(!sandbox.root.join("secret").exists());
            assert!(!sandbox.root.join(".overgit/local/backups").exists());
            assert!(sandbox.run("list --porcelain").stdout.is_empty());
        }
    }

    #[test]
    fn taking_upstream_overwrites_without_backups_and_keeps_base_clean() {
        let sandbox = Sandbox::new(&[("victim", b"pristine base\n")])
            .without_transports()
            .initialized();
        sandbox.commit_file("victim", b"overlay committed\n", "overlay");
        sandbox.run("detach");
        sandbox.write("victim", b"upstream\n");
        sandbox.commit_base(&["victim"], "upstream");
        sandbox.run("attach");
        sandbox.write("victim", b"uncommitted pre-sync\n");
        sandbox.cli("sync", 3);
        sandbox.write("victim", b"upstream\n");
        sandbox.run("resolve --take-upstream victim");
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
        sandbox.assert_file("victim", b"upstream\n");
        assert!(
            sandbox
                .git("status --porcelain --untracked-files=all")
                .is_empty()
        );
    }
    #[test]
    fn doctor_recovers_missing_overlay_index_content_and_metadata_excludes() {
        let sandbox = Sandbox::new(&[("victim", b"pristine base\n")])
            .without_transports()
            .initialized();
        sandbox.commit_file("victim", b"saved overlay\n", "saved");
        sandbox.overlay("update-index --force-remove -- victim");
        sandbox.write("victim", b"ordinary edit\n");
        sandbox.write(".overgit/gitdir/info/exclude", b"# custom\n");
        sandbox.cli("doctor", 4);
        sandbox.run("doctor --fix");
        sandbox.assert_file("victim", b"ordinary edit\n");
        assert_eq!(sandbox.overlay("show :victim"), b"saved overlay\n");
        let exclude =
            fs::read_to_string(sandbox.root.join(".overgit/gitdir/info/exclude")).unwrap();
        assert!(exclude.contains("# custom"));
        assert!(exclude.contains("/.overgit/local/"));
    }
}
