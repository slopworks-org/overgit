mod support;
#[cfg(test)]
mod tests {
    use crate::support::assert_file;
    use crate::support::{OutputExt as _, Sandbox};
    use std::{
        ffi::OsString,
        fs,
        os::unix::{ffi::OsStringExt as _, fs::symlink},
        path::{Path, PathBuf},
    };
    impl Sandbox {
        fn own(&self) {
            self.commit_file("tracked.txt", b"overlay\n", "overlay");
        }
    }

    fn redirect_directory(sandbox: &Sandbox, relative: &str, name: &str) -> PathBuf {
        let source = sandbox.root.join(relative);
        let outside = sandbox.temporary.path().join(name);
        fs::rename(&source, &outside).unwrap();
        symlink(&outside, &source).unwrap();
        outside
    }

    #[test]
    fn base_info_parent_symlink_is_rejected_before_any_external_write() {
        let sandbox = Sandbox::new(&[("tracked.txt", b"base\n")]).initialized();
        sandbox.own();
        let outside = redirect_directory(&sandbox, ".git/info", "base-info");
        let before = fs::read(outside.join("exclude")).unwrap();
        sandbox.cli("attach", 1);
        assert_eq!(fs::read(outside.join("exclude")).unwrap(), before);
        sandbox.assert_file("tracked.txt", b"overlay\n");
    }

    #[test]
    fn overlay_info_parent_symlink_is_rejected_before_doctor_fix() {
        let sandbox = Sandbox::new(&[("tracked.txt", b"base\n")]).initialized();
        let outside = redirect_directory(&sandbox, ".overgit/gitdir/info", "overlay-info");
        fs::write(outside.join("exclude"), b"# external sentinel\n").unwrap();
        sandbox.cli("doctor --fix", 1);
        assert_file(&outside, "exclude", b"# external sentinel\n");
    }

    #[test]
    fn git_object_parent_symlink_cannot_redirect_owned_content() {
        let sandbox = Sandbox::new(&[("tracked.txt", b"base\n")]).initialized();
        let outside = redirect_directory(&sandbox, ".overgit/gitdir/objects", "overlay-objects");
        let before = directory_entries(&outside);
        sandbox.write("private", b"never outside\n");
        sandbox.cli("add private", 1);
        assert_eq!(directory_entries(&outside), before);
        sandbox.assert_file("private", b"never outside\n");
    }

    fn directory_entries(path: &Path) -> Vec<PathBuf> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            entries.push(entry.path());
            if entry.file_type().unwrap().is_dir() {
                entries.extend(directory_entries(&entry.path()));
            }
        }
        entries.sort();
        entries
    }

    #[test]
    fn custom_hook_parent_symlink_cannot_redirect_hook_installation() {
        let sandbox = Sandbox::new(&[("tracked.txt", b"base\n")]).initialized();
        let outside = sandbox.temporary.path().join("outside-hooks");
        fs::create_dir(&outside).unwrap();
        fs::create_dir(sandbox.root.join("settings")).unwrap();
        symlink(&outside, sandbox.root.join("settings/redirect")).unwrap();
        sandbox.git("config core.hooksPath settings/redirect/hooks");
        sandbox.cli("hooks install", 1);
        assert!(fs::read_dir(outside).unwrap().next().is_none());
    }

    #[test]
    fn unrelated_non_utf8_base_path_does_not_block_utf8_ownership() {
        let sandbox = Sandbox::new(&[("tracked.txt", b"base\n")]).initialized();
        let oid = sandbox.git("rev-parse HEAD:tracked.txt");
        let mut record =
            format!("100644 {}\t", String::from_utf8(oid).unwrap().trim()).into_bytes();
        record.extend_from_slice(b"raw-\xff\0");
        sandbox.git_input(&[], &["update-index", "-z", "--index-info"], &record);
        let raw = OsString::from_vec(b"raw-\xff".to_vec());
        let hidden = sandbox
            .command("git")
            .args(["update-index", "--skip-worktree", "--"])
            .arg(&raw)
            .output()
            .unwrap();
        hidden.assert_success();
        sandbox.git("commit -m 'raw name'");
        sandbox.own();
        sandbox.run("detach");
        sandbox.assert_file("tracked.txt", b"base\n");
        sandbox.run("attach");
        sandbox.git("add --all");
        assert!(sandbox.git("diff --cached --name-only -z").is_empty());
    }

    #[test]
    fn passthrough_preserves_git_quiet_color_and_wildcard_options() {
        let sandbox = Sandbox::new(&[("tracked.txt", b"base\n")]).initialized();
        sandbox.own();
        sandbox.write("tracked.txt", b"modified\n");
        let quiet = sandbox.cli("diff --quiet", 1);
        assert!(quiet.stdout.is_empty());
        let wildcard = sandbox.run("diff -- '*.txt'");
        assert!(wildcard.stdout_text().contains("modified"));
        let log = sandbox.run("log --color=always --oneline -1");
        assert!(log.stdout.contains(&0x1b));
    }

    #[test]
    fn passthrough_inherits_user_prompt_and_external_diff_environment() {
        let sandbox = Sandbox::new(&[("tracked.txt", b"base\n")]).initialized();
        sandbox.own();
        let log = sandbox.temporary.path().join("git-calls");
        let output = sandbox.wrapped_cli(r#"printf '%s|%s|%s\n' "$*" "${GIT_TERMINAL_PROMPT-unset}" "${GIT_EXTERNAL_DIFF-unset}" >> "$WRAPPER_LOG""#)
            .args(["git", "status", "--porcelain"])
            .env("WRAPPER_LOG", &log)
            .env_remove("GIT_TERMINAL_PROMPT")
            .env("GIT_EXTERNAL_DIFF", "audit-diff-helper")
            .output()
            .unwrap();
        output.assert_success();
        let calls = fs::read_to_string(log).unwrap();
        assert!(
            calls
                .lines()
                .any(|line| line.contains("status --porcelain|unset|audit-diff-helper")),
            "{calls}"
        );
        assert!(
            calls.lines().any(|line| line.ends_with("|0|unset")),
            "plumbing must have a distinct deterministic environment\n{calls}"
        );
    }
    #[test]
    fn file_and_directory_rescues_include_named_recovery_metadata() {
        let sandbox = Sandbox::new(&[("tracked.txt", b"base\n")]).initialized();
        sandbox.own();
        sandbox.write("tracked.txt", b"unexpected edit\n");
        sandbox.run("attach");
        fs::remove_file(sandbox.root.join("tracked.txt")).unwrap();
        fs::create_dir(sandbox.root.join("tracked.txt")).unwrap();
        sandbox.write("tracked.txt/child", b"directory edit\n");
        sandbox.run("attach --force");
        let mut types = Vec::new();
        for entry in fs::read_dir(sandbox.root.join(".overgit/local/backups")).unwrap() {
            let directory = entry.unwrap().path();
            let metadata: serde_json::Value =
                serde_json::from_slice(&fs::read(directory.join("recovery.json")).unwrap())
                    .unwrap();
            assert_eq!(metadata["original_path"], "tracked.txt");
            assert!(metadata["timestamp_unix"].as_u64().unwrap() > 0);
            assert!(!metadata["reason"].as_str().unwrap().is_empty());
            assert!(!metadata["original_mode"].as_str().unwrap().is_empty());
            assert_eq!(metadata["content_location"], "content");
            assert_file(&directory, "path", b"tracked.txt");
            types.push(metadata["original_type"].as_str().unwrap().to_owned());
            if metadata["original_type"] == "directory" {
                assert_file(&directory, "content/child", b"directory edit\n");
            }
        }
        types.sort();
        assert_eq!(types, ["directory", "file"]);
    }
}
