mod support;
#[cfg(test)]
mod tests {
    use crate::support::Sandbox;
    use std::fs;
    #[test]
    fn detach_keeps_staged_overlay_when_base_checkout_overwrote_worktree() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own_file("f", b"staged private\n");
        sandbox.git("update-index --no-skip-worktree -- f");
        sandbox.git("checkout -- f");
        sandbox.run("detach");
        assert_eq!(sandbox.overlay("show :f"), b"staged private\n");
        sandbox.run("attach");
        sandbox.assert_file("f", b"staged private\n");
        sandbox.run("detach");
        fs::remove_file(sandbox.root.join(".overgit/local/detached.json")).unwrap();
        sandbox.run("detach");
        sandbox.run("attach");
        sandbox.assert_file("f", b"staged private\n");
    }
    #[test]
    fn ownership_preserves_non_utf8_exclude_and_never_leaks_private_file() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]);
        sandbox.init();
        let path = sandbox.root.join(".git/info/exclude");
        let mut original = fs::read(&path).unwrap();
        original.extend_from_slice(b"# local \xff\n");
        fs::write(&path, &original).unwrap();
        sandbox.own_file("private", b"secret\n");
        assert!(
            fs::read(path)
                .unwrap()
                .windows(10)
                .any(|bytes| bytes == b"# local \xff\n")
        );
        sandbox.git("add --all");
        assert!(sandbox.git("diff --cached --name-only").is_empty());
    }
    #[test]
    fn doctor_retains_content_edits_with_executable_mode_changes() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.commit_file("f", b"saved\n", "saved");
        sandbox.write("f", b"edited\n");
        sandbox.chmod("f", 0o755);
        let output = sandbox.output("doctor --fix");
        assert!(matches!(output.status.code(), Some(0 | 4)));
        sandbox.assert_file("f", b"edited\n");
        assert_ne!(sandbox.mode("f") & 0o111, 0);
    }
    #[test]
    fn doctor_preserves_raw_overlay_exclude_comments_while_repairing_patterns() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let file = sandbox.root.join(".overgit/gitdir/info/exclude");
        fs::write(&file, b"# raw \xff\n").unwrap();
        sandbox.run("doctor --fix");
        assert!(fs::read(file).unwrap().starts_with(b"# raw \xff\n"));
    }
    #[test]
    fn portable_manifest_publication_contains_base_snapshot_as_documented() {
        use base64::Engine as _;
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.run("rm f");
        sandbox.run("commit -m whiteout");
        let bytes = sandbox.overlay("show HEAD:.overgit/manifest.json");
        let manifest: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let encoded = manifest["entries"]["f"]["base"]["data"].as_str().unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap(),
            b"base\n"
        );
    }
}
