mod support;

#[cfg(test)]
mod tests {
    use crate::support::{
        OutputExt as _, Sandbox, assert_file, cli, cli_code, clone_base, git_ok, manifest, write,
    };
    use std::{
        fs,
        os::unix::fs::symlink,
        path::{Path, PathBuf},
    };

    fn overlay_origin(root: &Path) -> String {
        String::from_utf8(cli_code(root, "git remote get-url origin", 0).stdout)
            .unwrap()
            .trim()
            .to_owned()
    }

    fn read_linked_admin_dir(linked: &Path) -> PathBuf {
        let raw = fs::read_to_string(linked.join(".overgit/gitdir")).unwrap();
        PathBuf::from(raw.trim().strip_prefix("gitdir: ").unwrap())
    }

    fn convert_main_to_legacy(root: &Path) {
        fs::rename(root.join(".overgit/gitdir"), root.join(".overgit/.git")).unwrap();
    }

    fn valid_outside_git_dir(parent: &Path, name: &str) -> PathBuf {
        let outside = parent.join(name);
        fs::create_dir(&outside).unwrap();
        git_ok(&outside, "init --bare --initial-branch=main");
        fs::write(outside.join("sentinel"), b"untouched\n").unwrap();
        outside
    }

    #[test]
    fn clone_from_overgit_dir_resolves_gitdir_and_supports_pull() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        source.commit_file("owned.txt", b"v1\n", "v1");

        // Clone into an existing base checkout.
        let existing = source.temporary.path().join("existing");
        clone_base(source.temporary.path(), &source.root, &existing);
        let source_overgit = source.root.join(".overgit");
        let expected_gitdir = source.root.join(".overgit/gitdir");
        cli_code(&existing, &["clone", source_overgit.to_str().unwrap()], 0);
        assert_file(&existing, "owned.txt", b"v1\n");
        assert!(manifest(&existing)["entries"]["owned.txt"].is_object());
        assert_eq!(PathBuf::from(overlay_origin(&existing)), expected_gitdir);

        // Clone via --base into a fresh checkout.
        let fresh = source.temporary.path().join("fresh");
        cli_code(
            source.temporary.path(),
            &[
                "clone",
                source_overgit.to_str().unwrap(),
                fresh.to_str().unwrap(),
                "--base",
                source.root.to_str().unwrap(),
            ],
            0,
        );
        assert_file(&fresh, "owned.txt", b"v1\n");
        assert!(manifest(&fresh)["entries"]["owned.txt"].is_object());
        assert_eq!(PathBuf::from(overlay_origin(&fresh)), expected_gitdir);

        // Follow-up pull works after a new overlay commit in the source repo.
        source.commit_file("owned.txt", b"v2\n", "v2");
        cli_code(&existing, "pull --ff-only", 0);
        cli_code(&fresh, "pull --ff-only", 0);
        assert_file(&existing, "owned.txt", b"v2\n");
        assert_file(&fresh, "owned.txt", b"v2\n");
    }

    #[test]
    fn clone_handles_trailing_slash_and_relative_local_path() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        source.commit_file("owned.txt", b"overlay\n", "own");
        let expected_gitdir = source.root.join(".overgit/gitdir").canonicalize().unwrap();

        let trailing = source.temporary.path().join("trailing");
        clone_base(source.temporary.path(), &source.root, &trailing);
        let with_slash = format!("{}/", source.root.join(".overgit").display());
        cli_code(&trailing, &["clone", &with_slash], 0);
        assert_file(&trailing, "owned.txt", b"overlay\n");
        assert_eq!(
            PathBuf::from(overlay_origin(&trailing))
                .canonicalize()
                .unwrap(),
            expected_gitdir
        );

        let relative = source.temporary.path().join("relative");
        clone_base(source.temporary.path(), &source.root, &relative);
        cli_code(&relative, &["clone", "../base/.overgit"], 0);
        assert_file(&relative, "owned.txt", b"overlay\n");
        assert_eq!(
            PathBuf::from(overlay_origin(&relative))
                .canonicalize()
                .unwrap(),
            expected_gitdir
        );
    }

    #[test]
    fn clone_handles_local_path_containing_colon_after_slash() {
        let temp = tempfile::tempdir().unwrap();
        let source_root = temp.path().join("src:repo");
        fs::create_dir(&source_root).unwrap();
        git_ok(&source_root, "init --initial-branch=main");
        write(&source_root, "base.txt", b"base\n");
        git_ok(&source_root, "add --all");
        git_ok(&source_root, "commit -m base");
        cli_code(&source_root, "init", 0);
        write(&source_root, "owned.txt", b"colon path\n");
        cli_code(&source_root, "add owned.txt", 0);
        cli_code(&source_root, "commit -m own", 0);

        let dest = temp.path().join("dest");
        clone_base(temp.path(), &source_root, &dest);
        cli_code(&dest, &["clone", "../src:repo/.overgit"], 0);
        assert_file(&dest, "owned.txt", b"colon path\n");
        assert_eq!(
            PathBuf::from(overlay_origin(&dest)).canonicalize().unwrap(),
            source_root.join(".overgit/gitdir").canonicalize().unwrap()
        );
    }

    #[test]
    fn clone_is_idempotent_across_overgit_and_gitdir_and_rejects_different_origin() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        source.commit_file("owned.txt", b"overlay\n", "own");
        let other = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        other.commit_file("other.txt", b"other\n", "other");

        let source_overgit = source.root.join(".overgit");
        let source_gitdir = source.root.join(".overgit/gitdir");

        // Re-clone .overgit twice, then .overgit/gitdir.
        let dest_a = source.temporary.path().join("dest-a");
        clone_base(source.temporary.path(), &source.root, &dest_a);
        cli_code(&dest_a, &["clone", source_overgit.to_str().unwrap()], 0);
        cli_code(&dest_a, &["clone", source_overgit.to_str().unwrap()], 0);
        cli_code(&dest_a, &["clone", source_gitdir.to_str().unwrap()], 0);
        cli_code(&dest_a, &["clone", "../base/.overgit"], 0);
        cli_code(
            &dest_a,
            &["clone", &format!("{}/", source_overgit.display())],
            0,
        );
        assert_file(&dest_a, "owned.txt", b"overlay\n");

        // Clone .overgit/gitdir directly, then re-clone .overgit.
        let dest_b = source.temporary.path().join("dest-b");
        clone_base(source.temporary.path(), &source.root, &dest_b);
        cli_code(&dest_b, &["clone", source_gitdir.to_str().unwrap()], 0);
        assert_eq!(PathBuf::from(overlay_origin(&dest_b)), source_gitdir);
        cli_code(&dest_b, &["clone", source_overgit.to_str().unwrap()], 0);
        assert_file(&dest_b, "owned.txt", b"overlay\n");

        // Pre-migration origin stored as .overgit against a migrated .overgit/gitdir repo.
        cli_code(
            &dest_b,
            &[
                "git",
                "remote",
                "set-url",
                "origin",
                source_overgit.to_str().unwrap(),
            ],
            0,
        );
        cli_code(&dest_b, &["clone", source_overgit.to_str().unwrap()], 0);
        cli_code(&dest_b, &["clone", source_gitdir.to_str().unwrap()], 0);

        // A different source repo is rejected.
        let rejected = cli(
            &dest_b,
            &["clone", other.root.join(".overgit").to_str().unwrap()],
        );
        assert!(!rejected.status.success());
        assert!(
            rejected
                .stderr_text()
                .contains("existing overlay has a different origin"),
            "{}",
            rejected.stderr_text()
        );
    }

    #[test]
    fn clone_from_linked_worktree_overgit_and_admin_dir_both_work() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        source.commit_file("owned.txt", b"main overlay\n", "main");
        let linked = source.temporary.path().join("linked");
        source.run(&["worktree", "add", linked.to_str().unwrap(), "-b", "topic"]);
        write(&linked, "linked.txt", b"linked overlay\n");
        cli_code(&linked, "add linked.txt", 0);
        cli_code(&linked, "commit -m linked", 0);

        let linked_overgit = linked.join(".overgit");
        let linked_gitdir = linked.join(".overgit/gitdir");
        assert!(linked_gitdir.is_file());
        let admin_dir = read_linked_admin_dir(&linked);
        assert!(admin_dir.join("gitdir").is_file());
        assert!(admin_dir.join("commondir").is_file());

        // Clone via <worktree>/.overgit (where .overgit/gitdir is a regular gitfile).
        let dest_gitfile = source.temporary.path().join("dest-gitfile");
        clone_base(source.temporary.path(), &linked, &dest_gitfile);
        cli_code(
            &dest_gitfile,
            &["clone", linked_overgit.to_str().unwrap()],
            0,
        );
        assert_file(&dest_gitfile, "owned.txt", b"main overlay\n");
        assert_file(&dest_gitfile, "linked.txt", b"linked overlay\n");
        assert_eq!(PathBuf::from(overlay_origin(&dest_gitfile)), linked_gitdir);
        cli_code(
            &dest_gitfile,
            &["clone", linked_gitdir.to_str().unwrap()],
            0,
        );

        // Clone directly via <main>/.overgit/gitdir/worktrees/<name>.
        let dest_admin = source.temporary.path().join("dest-admin");
        clone_base(source.temporary.path(), &linked, &dest_admin);
        cli_code(&dest_admin, &["clone", admin_dir.to_str().unwrap()], 0);
        assert_file(&dest_admin, "owned.txt", b"main overlay\n");
        assert_file(&dest_admin, "linked.txt", b"linked overlay\n");
        assert_eq!(PathBuf::from(overlay_origin(&dest_admin)), admin_dir);
    }

    #[test]
    fn clone_from_legacy_overgit_and_dot_git_are_idempotent() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        source.commit_file("owned.txt", b"legacy overlay\n", "legacy");
        convert_main_to_legacy(&source.root);

        let legacy_overgit = source.root.join(".overgit");
        let legacy_dot_git = source.root.join(".overgit/.git");

        let dest = source.temporary.path().join("dest-legacy");
        clone_base(source.temporary.path(), &source.root, &dest);
        cli_code(&dest, &["clone", legacy_overgit.to_str().unwrap()], 0);
        assert_file(&dest, "owned.txt", b"legacy overlay\n");
        assert_eq!(PathBuf::from(overlay_origin(&dest)), legacy_overgit);

        // Re-cloning using .overgit/.git matches the existing legacy .overgit origin.
        cli_code(&dest, &["clone", legacy_dot_git.to_str().unwrap()], 0);
        assert_file(&dest, "owned.txt", b"legacy overlay\n");

        // And cloning directly from .overgit/.git then re-cloning .overgit also matches.
        let dest_direct = source.temporary.path().join("dest-legacy-direct");
        clone_base(source.temporary.path(), &source.root, &dest_direct);
        cli_code(
            &dest_direct,
            &["clone", legacy_dot_git.to_str().unwrap()],
            0,
        );
        assert_file(&dest_direct, "owned.txt", b"legacy overlay\n");
        assert_eq!(PathBuf::from(overlay_origin(&dest_direct)), legacy_dot_git);
        cli_code(
            &dest_direct,
            &["clone", legacy_overgit.to_str().unwrap()],
            0,
        );
        assert_file(&dest_direct, "owned.txt", b"legacy overlay\n");
    }

    #[test]
    fn clone_normal_checkout_with_non_git_gitdir_entry_uses_dot_git() {
        for is_dir in [false, true] {
            let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
            source.commit_file("owned.txt", b"overlay\n", "own");

            let checkout = source.temporary.path().join("normal-checkout");
            let mut cmd = crate::support::command("git", source.temporary.path());
            cmd.args(["-c", "protocol.file.allow=always", "clone"])
                .arg(source.root.join(".overgit/gitdir"))
                .arg(&checkout);
            cmd.output().unwrap().assert_success();
            if is_dir {
                fs::create_dir(checkout.join("gitdir")).unwrap();
                fs::write(checkout.join("gitdir/readme"), b"not a git dir\n").unwrap();
            } else {
                fs::write(checkout.join("gitdir"), b"not a gitfile\n").unwrap();
            }

            let dest = source.temporary.path().join("dest");
            clone_base(source.temporary.path(), &source.root, &dest);
            cli_code(&dest, &["clone", checkout.to_str().unwrap()], 0);
            assert_file(&dest, "owned.txt", b"overlay\n");
            assert_eq!(PathBuf::from(overlay_origin(&dest)), checkout);
        }
    }

    #[test]
    fn clone_rejects_symlink_at_overgit_gitdir() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let outside = valid_outside_git_dir(source.temporary.path(), "outside-gitdir");
        fs::remove_dir_all(source.root.join(".overgit/gitdir")).unwrap();
        symlink(&outside, source.root.join(".overgit/gitdir")).unwrap();

        let dest = source.temporary.path().join("dest");
        clone_base(source.temporary.path(), &source.root, &dest);
        let out = cli(
            &dest,
            &["clone", source.root.join(".overgit").to_str().unwrap()],
        );
        assert!(!out.status.success());
        assert!(
            out.stderr_text().contains("symlink"),
            "{}",
            out.stderr_text()
        );
        assert_file(&outside, "sentinel", b"untouched\n");
    }

    #[test]
    fn clone_rejects_dangling_symlink_at_overgit_gitdir() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let missing = source.temporary.path().join("does-not-exist");
        fs::remove_dir_all(source.root.join(".overgit/gitdir")).unwrap();
        symlink(&missing, source.root.join(".overgit/gitdir")).unwrap();

        let dest = source.temporary.path().join("dest");
        clone_base(source.temporary.path(), &source.root, &dest);
        let out = cli(
            &dest,
            &["clone", source.root.join(".overgit").to_str().unwrap()],
        );
        assert!(!out.status.success());
        assert!(
            out.stderr_text().contains("symlink"),
            "{}",
            out.stderr_text()
        );
    }

    #[test]
    fn clone_rejects_symlinked_overgit_directory() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let outside = source.temporary.path().join("outside-overgit");
        fs::rename(source.root.join(".overgit"), &outside).unwrap();
        fs::write(outside.join("sentinel"), b"untouched\n").unwrap();
        symlink(&outside, source.root.join(".overgit")).unwrap();

        let dest = source.temporary.path().join("dest");
        clone_base(source.temporary.path(), &source.root, &dest);
        let out = cli(
            &dest,
            &["clone", source.root.join(".overgit").to_str().unwrap()],
        );
        assert!(!out.status.success());
        assert!(
            out.stderr_text().contains("symlink"),
            "{}",
            out.stderr_text()
        );
        assert_file(&outside, "sentinel", b"untouched\n");
    }

    #[test]
    fn clone_rejects_gitfile_pointing_to_symlinked_target() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let outside = valid_outside_git_dir(source.temporary.path(), "outside-target");
        let link = source.temporary.path().join("link-to-outside");
        symlink(&outside, &link).unwrap();
        fs::remove_dir_all(source.root.join(".overgit/gitdir")).unwrap();
        fs::write(
            source.root.join(".overgit/gitdir"),
            format!("gitdir: {}\n", link.display()),
        )
        .unwrap();

        let dest = source.temporary.path().join("dest");
        clone_base(source.temporary.path(), &source.root, &dest);
        let out = cli(
            &dest,
            &["clone", source.root.join(".overgit").to_str().unwrap()],
        );
        assert!(!out.status.success());
        assert!(
            out.stderr_text().contains("symlink"),
            "{}",
            out.stderr_text()
        );
        assert_file(&outside, "sentinel", b"untouched\n");
    }

    #[test]
    fn clone_rejects_symlink_at_legacy_dot_git() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let outside = valid_outside_git_dir(source.temporary.path(), "outside-legacy");
        fs::remove_dir_all(source.root.join(".overgit/gitdir")).unwrap();
        symlink(&outside, source.root.join(".overgit/.git")).unwrap();

        let dest = source.temporary.path().join("dest");
        clone_base(source.temporary.path(), &source.root, &dest);
        let out = cli(
            &dest,
            &["clone", source.root.join(".overgit").to_str().unwrap()],
        );
        assert!(!out.status.success());
        assert!(
            out.stderr_text().contains("symlink"),
            "{}",
            out.stderr_text()
        );
        assert_file(&outside, "sentinel", b"untouched\n");
    }

    #[test]
    fn clone_rejects_symlinked_head_inside_overgit_gitdir() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let outside = source.temporary.path().join("outside-head");
        fs::write(&outside, b"ref: refs/heads/main\n").unwrap();
        let head = source.root.join(".overgit/gitdir/HEAD");
        fs::remove_file(&head).unwrap();
        symlink(&outside, &head).unwrap();

        let dest = source.temporary.path().join("dest");
        clone_base(source.temporary.path(), &source.root, &dest);
        let out = cli(
            &dest,
            &["clone", source.root.join(".overgit").to_str().unwrap()],
        );
        assert!(!out.status.success());
        assert!(
            out.stderr_text().contains("symlink"),
            "{}",
            out.stderr_text()
        );
        assert_eq!(fs::read(&outside).unwrap(), b"ref: refs/heads/main\n");
    }

    #[test]
    fn clone_rejects_symlinked_commondir_target() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        source.commit_file("owned.txt", b"main overlay\n", "main");
        let linked = source.temporary.path().join("linked");
        source.run(&["worktree", "add", linked.to_str().unwrap(), "-b", "topic"]);
        let admin_dir = read_linked_admin_dir(&linked);

        let outside = valid_outside_git_dir(source.temporary.path(), "outside-common");
        let link = source.temporary.path().join("common-link");
        symlink(&outside, &link).unwrap();
        fs::write(admin_dir.join("commondir"), format!("{}\n", link.display())).unwrap();

        let dest = source.temporary.path().join("dest");
        clone_base(source.temporary.path(), &linked, &dest);
        let out = cli(&dest, &["clone", linked.join(".overgit").to_str().unwrap()]);
        assert!(!out.status.success());
        assert!(
            out.stderr_text().contains("symlink"),
            "{}",
            out.stderr_text()
        );
        assert_file(&outside, "sentinel", b"untouched\n");
    }

    #[test]
    fn clone_rejects_symlinked_reftable_alongside_refs() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        assert!(source.root.join(".overgit/gitdir/refs").is_dir());
        let outside = source.temporary.path().join("outside-reftable");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("sentinel"), b"untouched\n").unwrap();
        symlink(&outside, source.root.join(".overgit/gitdir/reftable")).unwrap();

        let dest = source.temporary.path().join("dest");
        clone_base(source.temporary.path(), &source.root, &dest);
        let out = cli(
            &dest,
            &["clone", source.root.join(".overgit").to_str().unwrap()],
        );
        assert!(!out.status.success());
        assert!(
            out.stderr_text().contains("symlink"),
            "{}",
            out.stderr_text()
        );
        assert_file(&outside, "sentinel", b"untouched\n");
    }

    #[test]
    fn clone_normal_checkout_with_non_dir_or_empty_gitfile_gitdir_uses_dot_git() {
        for content in [
            &b"gitdir: README.md\n"[..],
            &b"gitdir: \n"[..],
            &b"gitdir: \r\n"[..],
        ] {
            let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
            source.commit_file("owned.txt", b"overlay\n", "own");

            let checkout = source.temporary.path().join("normal-checkout");
            let mut cmd = crate::support::command("git", source.temporary.path());
            cmd.args(["-c", "protocol.file.allow=always", "clone"])
                .arg(source.root.join(".overgit/gitdir"))
                .arg(&checkout);
            cmd.output().unwrap().assert_success();
            fs::write(checkout.join("README.md"), b"not a git dir\n").unwrap();
            fs::write(checkout.join("gitdir"), content).unwrap();

            let dest = source.temporary.path().join("dest");
            clone_base(source.temporary.path(), &source.root, &dest);
            cli_code(&dest, &["clone", checkout.to_str().unwrap()], 0);
            assert_file(&dest, "owned.txt", b"overlay\n");
            assert_eq!(PathBuf::from(overlay_origin(&dest)), checkout);
        }
    }

    #[test]
    fn clone_linked_worktree_cross_spelling_idempotency_and_main_mismatch() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        source.commit_file("owned.txt", b"main overlay\n", "main");
        let linked = source.temporary.path().join("linked");
        source.run(&["worktree", "add", linked.to_str().unwrap(), "-b", "topic"]);
        write(&linked, "linked.txt", b"linked overlay\n");
        cli_code(&linked, "add linked.txt", 0);
        cli_code(&linked, "commit -m linked", 0);

        let main_overgit = source.root.join(".overgit");
        let linked_overgit = linked.join(".overgit");
        let admin_dir = read_linked_admin_dir(&linked);

        // Clone <worktree>/.overgit, then re-clone <main>/.overgit/gitdir/worktrees/<name>.
        let dest_from_worktree = source.temporary.path().join("dest-from-worktree");
        clone_base(source.temporary.path(), &linked, &dest_from_worktree);
        cli_code(
            &dest_from_worktree,
            &["clone", linked_overgit.to_str().unwrap()],
            0,
        );
        cli_code(
            &dest_from_worktree,
            &["clone", admin_dir.to_str().unwrap()],
            0,
        );
        assert_file(&dest_from_worktree, "linked.txt", b"linked overlay\n");

        // Clone <main>/.overgit/gitdir/worktrees/<name>, then re-clone <worktree>/.overgit.
        let dest_from_admin = source.temporary.path().join("dest-from-admin");
        clone_base(source.temporary.path(), &linked, &dest_from_admin);
        cli_code(&dest_from_admin, &["clone", admin_dir.to_str().unwrap()], 0);
        cli_code(
            &dest_from_admin,
            &["clone", linked_overgit.to_str().unwrap()],
            0,
        );
        assert_file(&dest_from_admin, "linked.txt", b"linked overlay\n");

        // Main overlay and linked worktree overlay remain distinct origins.
        let dest_main = source.temporary.path().join("dest-main");
        clone_base(source.temporary.path(), &source.root, &dest_main);
        cli_code(&dest_main, &["clone", main_overgit.to_str().unwrap()], 0);
        let rejected = cli(&dest_main, &["clone", linked_overgit.to_str().unwrap()]);
        assert!(!rejected.status.success());
        assert!(
            rejected
                .stderr_text()
                .contains("existing overlay has a different origin"),
            "{}",
            rejected.stderr_text()
        );
    }

    #[test]
    fn clone_file_url_is_not_rewritten_as_local_path() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        source.commit_file("owned.txt", b"overlay\n", "own");
        let gitdir_url = format!("file://{}", source.root.join(".overgit/gitdir").display());
        let overgit_url = format!("file://{}", source.root.join(".overgit").display());

        let dest_ok = source.temporary.path().join("dest-ok");
        clone_base(source.temporary.path(), &source.root, &dest_ok);
        cli_code(&dest_ok, &["clone", &gitdir_url], 0);
        assert_file(&dest_ok, "owned.txt", b"overlay\n");
        assert_eq!(overlay_origin(&dest_ok), gitdir_url);

        let dest_err = source.temporary.path().join("dest-err");
        clone_base(source.temporary.path(), &source.root, &dest_err);
        let out = cli(&dest_err, &["clone", &overgit_url]);
        assert!(!out.status.success());
    }

    #[test]
    fn clone_direct_gitdir_path_rejects_symlink_target_and_symlinked_head() {
        // Direct path to a gitfile pointing to a symlinked target.
        let source_a = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let outside = valid_outside_git_dir(source_a.temporary.path(), "outside-direct");
        let link = source_a.temporary.path().join("link-to-outside");
        symlink(&outside, &link).unwrap();
        let gitdir_a = source_a.root.join(".overgit/gitdir");
        fs::remove_dir_all(&gitdir_a).unwrap();
        fs::write(&gitdir_a, format!("gitdir: {}\n", link.display())).unwrap();

        let dest_a = source_a.temporary.path().join("dest-a");
        clone_base(source_a.temporary.path(), &source_a.root, &dest_a);
        let out_a = cli(&dest_a, &["clone", gitdir_a.to_str().unwrap()]);
        assert!(!out_a.status.success());
        assert!(
            out_a.stderr_text().contains("symlink"),
            "{}",
            out_a.stderr_text()
        );
        assert_file(&outside, "sentinel", b"untouched\n");

        // Direct path to a gitdir with a symlinked HEAD.
        let source_b = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let outside_head = source_b.temporary.path().join("outside-head");
        fs::write(&outside_head, b"ref: refs/heads/main\n").unwrap();
        let gitdir_b = source_b.root.join(".overgit/gitdir");
        let head = gitdir_b.join("HEAD");
        fs::remove_file(&head).unwrap();
        symlink(&outside_head, &head).unwrap();

        let dest_b = source_b.temporary.path().join("dest-b");
        clone_base(source_b.temporary.path(), &source_b.root, &dest_b);
        let out_b = cli(&dest_b, &["clone", gitdir_b.to_str().unwrap()]);
        assert!(!out_b.status.success());
        assert!(
            out_b.stderr_text().contains("symlink"),
            "{}",
            out_b.stderr_text()
        );
        assert_eq!(fs::read(&outside_head).unwrap(), b"ref: refs/heads/main\n");
    }

    #[test]
    fn clone_rejects_crlf_gitfile_pointing_to_symlinked_target() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let outside = valid_outside_git_dir(source.temporary.path(), "outside-crlf");
        let link = source.temporary.path().join("link-crlf");
        symlink(&outside, &link).unwrap();
        let overgit = source.root.join(".overgit");
        let gitdir = overgit.join("gitdir");
        fs::remove_dir_all(&gitdir).unwrap();
        fs::write(&gitdir, format!("gitdir: {}\r\n", link.display())).unwrap();

        let dest = source.temporary.path().join("dest");
        clone_base(source.temporary.path(), &source.root, &dest);

        for target in [&overgit, &gitdir] {
            let out = cli(&dest, &["clone", target.to_str().unwrap()]);
            assert!(!out.status.success());
            assert!(
                out.stderr_text().contains("symlink"),
                "{}",
                out.stderr_text()
            );
            assert_file(&outside, "sentinel", b"untouched\n");
        }
    }

    #[test]
    fn clone_rejects_commondir_with_trailing_space_and_crlf_symlink_target() {
        let source = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        source.commit_file("owned.txt", b"main overlay\n", "main");
        let linked = source.temporary.path().join("linked");
        source.run(&["worktree", "add", linked.to_str().unwrap(), "-b", "topic"]);
        let admin_dir = read_linked_admin_dir(&linked);

        let outside = valid_outside_git_dir(source.temporary.path(), "outside-common-ws");
        let link = source.temporary.path().join("common-link-ws");
        symlink(&outside, &link).unwrap();
        fs::write(
            admin_dir.join("commondir"),
            format!("{} \r\n", link.display()),
        )
        .unwrap();

        let dest = source.temporary.path().join("dest");
        clone_base(source.temporary.path(), &linked, &dest);
        let out = cli(&dest, &["clone", linked.join(".overgit").to_str().unwrap()]);
        assert!(!out.status.success());
        assert!(
            out.stderr_text().contains("symlink"),
            "{}",
            out.stderr_text()
        );
        assert_file(&outside, "sentinel", b"untouched\n");
    }
}
