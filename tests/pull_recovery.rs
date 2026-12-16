mod support;
#[cfg(test)]
mod tests {
    use crate::support::assert_file;
    use crate::support::contains_bytes;
    use crate::support::{
        OVERGIT, Pair, cli_code as cli, command, git_ok as git, with_git_wrapper,
    };
    use std::{fs, path::Path};

    #[test]
    fn interrupted_pull_rescues_staged_bytes_and_preserves_current_excludes() {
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
                .join(".overgit/local/pull/install.json")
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
        let staged = b"unique staged after interrupted pull\n";
        fs::write(pair.destination.join("f"), staged).unwrap();
        cli(&pair.destination, "git add f", 0);
        fs::write(pair.destination.join("f"), b"common overlay\n").unwrap();
        let exclude = pair.destination.join(".git/info/exclude");
        let mut rules = fs::read(&exclude).unwrap();
        rules.extend_from_slice(b"\nmanual-protection-after-crash\n");
        fs::write(&exclude, rules).unwrap();
        let edited_manifest = edit_manifest(&pair.destination);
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
        cli(&pair.destination, "git reflog expire --expire=now --all", 0);
        cli(&pair.destination, "git gc --prune=now", 0);
        assert!(contains_bytes(
            &pair.destination.join(".overgit/local/backups"),
            &edited_manifest
        ));
        assert!(contains_bytes(
            &pair.destination.join(".overgit/local/backups"),
            staged
        ));
        assert!(
            fs::read_to_string(exclude)
                .unwrap()
                .contains("manual-protection-after-crash")
        );
        assert_file(&pair.destination, "f", b"common overlay\n");
    }
    #[test]
    fn pull_journals_mask_membership_at_installation() {
        use std::os::unix::process::ExitStatusExt as _;
        for (when, releasing) in [
            ("fetch", false),
            ("fetch", true),
            ("read-tree", false),
            ("read-tree", true),
        ] {
            let pair = Pair::new();
            let source = &pair.source;
            let dest = &pair.destination;
            cli(source, "rm --pattern '*.mask'", 0);
            cli(source, "commit -m mask", 0);
            if releasing {
                cli(dest, "pull --ff-only", 0);
                cli(source, "restore --pattern '*.mask'", 0);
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
    }
    fn edit_manifest(root: &Path) -> Vec<u8> {
        use base64::Engine as _;
        let path = root.join(".overgit/manifest.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["entries"]["only-unstaged-whiteout"] = serde_json::json!({
            "kind": "delete", "base": {"mode": "100644", "data": base64::engine::general_purpose::STANDARD.encode(b"unique unstaged fork")}
        });
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        fs::write(path, &bytes).unwrap();
        bytes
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
