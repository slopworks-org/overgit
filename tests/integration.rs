mod support;
#[cfg(test)]
mod tests {
    mod base;

    use crate::support::*;
    use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

    #[test]
    fn opaque_manifest_rejects_overlapping_or_unsafe_paths() {
        use serde_json::json;
        let sandbox = Sandbox::new(&[("safe", b"untouched")]).initialized();
        let add = json!({"kind":"add","base":null});
        let delete = json!({"kind":"delete","base":{"mode":"100644","data":""}});
        for (opaque, entries) in [
            (json!([""]), json!({})),
            (json!(["."]), json!({})),
            (json!(["a/../b"]), json!({})),
            (json!([".git/info"]), json!({})),
            (json!(["a/"]), json!({})),
            (json!(["rules", "rules/nested"]), json!({})),
            (json!(["Rules", "rules"]), json!({})),
            (json!(["rules"]), json!({"rules":add})),
            (json!(["rules/a"]), json!({"RULES":add})),
            (json!(["rules"]), json!({"Rules/a":add})),
            (json!(["rules"]), json!({"rules/a":delete})),
        ] {
            let invalid = json!({"version":2,"entries":entries,"opaque":opaque});
            write(
                &sandbox.root,
                ".overgit/manifest.json",
                &serde_json::to_vec(&invalid).unwrap(),
            );
            sandbox.reject("attach");
            sandbox.assert_file("safe", b"untouched");
            assert_eq!(git_ok(&sandbox.root, "ls-files -v safe"), b"H safe\n");
        }
    }

    #[test]
    fn opaque_directory_squashes_whiteouts_and_mounts_only_the_replacement() {
        let sandbox = Sandbox::new(&[
            (".agents/team/default", b"team"),
            (".agents/old", b"obsolete"),
            (".agents/config", b"base"),
            (".agents-other/keep", b"sibling"),
        ])
        .initialized();
        let root = &sandbox.root;
        sandbox.run("rm .agents/old .agents/team");
        assert_eq!(manifest(root)["entries"][".agents/old"]["kind"], "delete");
        sandbox.run("rm .agents .agents/team");
        assert_eq!(manifest(root)["opaque"], serde_json::json!([".agents"]));
        assert_eq!(manifest(root)["entries"], serde_json::json!({}));
        assert!(!root.join(".agents").exists());
        assert_file(root, ".agents-other/keep", b"sibling");
        assert_eq!(
            sandbox.run("list --kind opaque --porcelain").stdout,
            b"opaque\t.agents\0"
        );

        write(root, ".agents/config", b"my config");
        write(root, ".agents/new/tool", b"my tool");
        sandbox.run("add .agents");
        sandbox.clean_base();
        assert_eq!(
            manifest(root)["entries"][".agents/config"]["kind"],
            "replace"
        );
        assert_eq!(manifest(root)["entries"][".agents/new/tool"]["kind"], "add");
        let inspect = sandbox.run("inspect --porcelain .agents .agents/old .agents/config");
        assert_eq!(inspect.stdout, b"overlay\topaque\t.agents\0overlay\topaque\t.agents/old\0overlay\treplace\t.agents/config\0");
        let status = sandbox.run("status --porcelain").json();
        assert_eq!(status["opaque"], serde_json::json!([".agents"]));
        sandbox.run("commit -m 'replace agents'");

        sandbox.upstream(&[
            (".agents/old", None),
            (".agents/team/default", Some(b"changed")),
            (".agents/team/new", Some(b"upstream")),
        ]);
        assert!(!root.join(".agents/team").exists());
        assert_file(root, ".agents/config", b"my config");
        assert_file(root, ".agents/new/tool", b"my tool");
        sandbox.run("sync");
        sandbox.clean_base();

        sandbox.run("rm .agents/config");
        assert!(manifest(root)["entries"].get(".agents/config").is_none());
        assert!(!root.join(".agents/config").exists());
        assert_eq!(
            git_ok(root, "ls-files -v -- .agents/config"),
            b"S .agents/config\n"
        );
        sandbox.run("detach");
        assert_file(root, ".agents/team/default", b"changed");
        assert_file(root, ".agents/team/new", b"upstream");
        assert!(!root.join(".agents/new").exists());
        sandbox.run("attach");
        sandbox.run("untrack .agents");
        assert!(manifest(root).get("opaque").is_none());
        assert_file(root, ".agents/config", b"base");
        assert_file(root, ".agents/team/new", b"upstream");
        assert!(!root.join(".agents/new").exists());
        sandbox.clean_base();
    }

    #[test]
    fn opaque_replacements_can_switch_files_symlinks_and_directories() {
        let sandbox = Sandbox::new(&[
            ("rules/tool", b"base file"),
            ("rules/skills/nested/item", b"base skill"),
        ])
        .initialized();
        let root = &sandbox.root;
        sandbox.run("rm rules");
        let external = sandbox.temporary.path().join("external");
        write(&external, "nested/item", b"external skill");
        write(root, "rules/tool/new/script", b"personal script");
        symlink(&external, root.join("rules/skills")).unwrap();
        sandbox.run("add rules");
        sandbox.run("commit -m 'replace rules with a different layout'");
        sandbox.clean_base();
        let reader = sandbox.temporary.path().join("reader");
        cli_code(
            sandbox.temporary.path(),
            &[
                "clone",
                root.join(".overgit/gitdir").to_str().unwrap(),
                reader.to_str().unwrap(),
                "--base",
                root.to_str().unwrap(),
            ],
            0,
        );
        assert_file(&reader, "rules/tool/new/script", b"personal script");
        assert_eq!(
            fs::read_link(reader.join("rules/skills")).unwrap(),
            external
        );
        sandbox.run("sync");
        sandbox.run("doctor");
        sandbox.run("status --all");
        sandbox.run("detach");
        assert_file(root, "rules/tool", b"base file");
        assert_file(root, "rules/skills/nested/item", b"base skill");
        sandbox.run("attach");
        assert_eq!(fs::read_link(root.join("rules/skills")).unwrap(), external);
        assert_file(root, "rules/tool/new/script", b"personal script");
        sandbox.clean_base();

        write(root, "rules/tool/untracked", b"untracked");
        sandbox.reject("untrack rules");
        assert_file(root, "rules/tool/untracked", b"untracked");
        assert_file(root, "rules/tool/new/script", b"personal script");
        assert_eq!(manifest(root)["opaque"], serde_json::json!(["rules"]));
        fs::remove_file(root.join("rules/tool/untracked")).unwrap();

        sandbox.run("untrack rules");
        assert_file(root, "rules/tool", b"base file");
        assert_file(root, "rules/skills/nested/item", b"base skill");
        assert_file(&external, "nested/item", b"external skill");
        sandbox.run("commit -m 'release the directory'");
        cli_code(&reader, "pull --ff-only", 0);
        assert_file(&reader, "rules/tool", b"base file");
        assert_file(&reader, "rules/skills/nested/item", b"base skill");
        assert!(git_ok(&reader, "status --porcelain -uall").is_empty());
        sandbox.clean_base();
    }

    #[test]
    fn opaque_attach_preserves_detached_state_when_obstructed_and_force_clears_obstruction() {
        let sandbox = Sandbox::new(&[("rules/a", b"base a"), ("rules/tool/base", b"base tool")]);
        let root = &sandbox.root;
        sandbox.init();
        sandbox.run("rm rules");
        sandbox.own_file("rules/tool", b"overlay tool");
        sandbox.run("commit -m 'replace rules'");
        sandbox.run("detach");
        fs::remove_file(root.join("rules/a")).unwrap();
        write(root, "rules/a/keep", b"obstructing directory");
        write(root, "rules/tool/local", b"untracked tool data");
        let flags = git_ok(root, "ls-files -v -z");
        let marker = content(root, ".overgit/local/detached.json");
        let exclude = content(root, ".git/info/exclude");
        // Without --force, directory obstruction refuses and preserves detached state.
        sandbox.reject("attach");
        assert_eq!(git_ok(root, "ls-files -v -z"), flags);
        assert_file(root, "rules/tool/base", b"base tool");
        assert_file(root, "rules/tool/local", b"untracked tool data");
        assert_file(root, "rules/a/keep", b"obstructing directory");
        assert_eq!(content(root, ".overgit/local/detached.json"), marker);
        assert_eq!(content(root, ".git/info/exclude"), exclude);
        assert!(!root.join(".overgit/local/mutation.json").exists());

        // Even with --force, file_or_directory non-empty dir ("rules/tool" with untracked child) refuses and rolls back.
        let saved = sandbox.temporary.path();
        fs::rename(root.join("rules/a"), saved.join("saved-a")).unwrap();
        sandbox.reject("attach --force");
        assert_file(root, "rules/tool/local", b"untracked tool data");
        assert_eq!(content(root, ".overgit/local/detached.json"), marker);

        fs::rename(root.join("rules/tool/local"), saved.join("saved-local")).unwrap();
        sandbox.run("attach");
        assert_file(root, "rules/tool", b"overlay tool");
        sandbox.clean_base();
    }

    #[test]
    fn opaque_parent_squashes_an_overlay_only_directory_after_its_last_file_is_gone() {
        let sandbox = Sandbox::new(&[]).initialized();
        sandbox.write("config/nested/local", b"local");
        sandbox.run("add config/nested");
        sandbox.run("rm config/nested");
        assert!(sandbox.root.join("config").is_dir());
        sandbox.run("rm config");
        assert!(!sandbox.root.join("config").exists());
        assert_eq!(
            manifest(&sandbox.root)["opaque"],
            serde_json::json!(["config"])
        );
        sandbox.run("untrack config");
        assert!(manifest(&sandbox.root).get("opaque").is_none());
    }

    #[test]
    fn aborting_sync_restores_an_implicitly_hidden_file_and_its_original_base_flags() {
        let sandbox = Sandbox::new(&[("rules/file", b"original\n")]).initialized();
        sandbox.run("rm rules");
        sandbox.write("rules/file", b"personal\n");
        sandbox.run("add --override rules/file");
        sandbox.upstream(&[
            ("rules/new", Some(b"introduced")),
            ("rules/file", Some(b"upstream\n")),
        ]);
        git_ok(&sandbox.root, "update-index --no-skip-worktree rules/new");
        git_ok(&sandbox.root, "checkout -- rules/new");
        let flags = git_ok(&sandbox.root, "ls-files -v -z");
        sandbox.cli("sync", 3);
        assert!(!sandbox.root.join("rules/new").exists());
        sandbox.cli("sync --dry-run --only rules", 4);
        sandbox.run("sync --abort");
        sandbox.assert_file("rules/new", b"introduced");
        sandbox.assert_file("rules/file", b"personal\n");
        assert_eq!(git_ok(&sandbox.root, "ls-files -v -z"), flags);
    }

    #[test]
    fn opaque_directory_stays_hidden_when_upstream_replaces_it_with_a_file() {
        let sandbox = Sandbox::new(&[("rules/base", b"base")]).initialized();
        sandbox.run("rm rules");
        sandbox.run("detach");
        fs::remove_file(sandbox.root.join("rules/base")).unwrap();
        fs::remove_dir(sandbox.root.join("rules")).unwrap();
        sandbox.write("rules", b"new upstream file");
        git_ok(&sandbox.root, "add --all");
        git_ok(&sandbox.root, "commit -m 'replace base directory'");
        sandbox.run("attach");
        sandbox.run("sync");
        assert!(!sandbox.root.join("rules").exists());
        sandbox.clean_base();
        sandbox.run("untrack rules");
        sandbox.assert_file("rules", b"new upstream file");
        sandbox.clean_base();
    }

    #[test]
    fn opaque_attach_and_restore_preserve_a_new_base_file_above_empty_masks() {
        let sandbox = Sandbox::new(&[
            ("assets/icons/icon", b"icon"),
            ("assets/fonts/font", b"font"),
        ]);
        let root = &sandbox.root;
        sandbox.init();
        sandbox.run("rm assets/icons assets/fonts");
        sandbox.run("detach");
        git_ok(root, "rm -r assets");
        write(root, "assets", b"upstream file");
        git_ok(root, "add assets");
        git_ok(root, "commit -m 'replace assets with a file'");

        sandbox.run("attach");
        assert_file(root, "assets", b"upstream file");
        assert_eq!(git_ok(root, "ls-files -v assets"), b"H assets\n");
        assert_eq!(
            manifest(root)["opaque"],
            serde_json::json!(["assets/fonts", "assets/icons"])
        );

        sandbox.run("untrack assets/icons");
        assert_eq!(
            manifest(root)["opaque"],
            serde_json::json!(["assets/fonts"])
        );
        sandbox.run("untrack --all");
        assert!(manifest(root).get("opaque").is_none());
        assert_file(root, "assets", b"upstream file");
        assert_eq!(git_ok(root, "ls-files -v assets"), b"H assets\n");
        sandbox.clean_base();
    }

    #[test]
    fn dropping_an_explicit_opaque_replacement_keeps_the_new_base_file_hidden() {
        let sandbox = Sandbox::new(&[("rules/base", b"base")]).initialized();
        let root = &sandbox.root;
        sandbox.run("rm rules");
        sandbox.own_file("rules/added", b"my rules");
        sandbox.upstream(&[("rules/added", Some(b"upstream collision"))]);
        cli_code(root, "sync", 3);
        sandbox.run("resolve --drop rules/added");
        assert!(!root.join("rules/added").exists());
        assert_eq!(manifest(root)["entries"], serde_json::json!({}));
        sandbox.clean_base();
        sandbox.run("untrack rules");
        assert_file(root, "rules/added", b"upstream collision");
    }

    #[test]
    fn ownership_lifecycle_keeps_base_clean_and_captures_only_overlay_content() {
        let sandbox = Sandbox::new(&[
            ("config", b"base\n"),
            ("obsolete", b"old\n"),
            ("untouched", b"safe\n"),
        ])
        .initialized();
        sandbox.write("config", b"personal\n");
        sandbox.write("tools/dev", b"#!/bin/sh\n");
        sandbox.run("add config tools");
        sandbox.run("rm obsolete");
        sandbox.clean_base();
        sandbox.run("commit -m 'personal setup'");
        let tree = String::from_utf8(sandbox.overlay("ls-tree -r --name-only HEAD")).unwrap();
        assert!(tree.contains("config\n"));
        assert!(tree.contains("tools/dev\n"));
        assert!(!tree.contains("untouched\n"));
        assert!(!sandbox.root.join("obsolete").exists());
        assert_eq!(sandbox.overlay("show HEAD:config"), b"personal\n");
        sandbox.run("untrack --all");
        sandbox.assert_file("config", b"base\n");
        sandbox.assert_file("obsolete", b"old\n");
        assert!(!sandbox.root.join("tools/dev").exists());
        sandbox.clean_base();
    }

    #[test]
    fn untrack_and_rm_reject_unstaged_overlay_edits_and_force_overwrites_without_backups() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]).initialized();
        sandbox.commit_file("config", b"owned\n", "own");
        sandbox.write("config", b"uncommitted unique bytes\n");
        sandbox.reject("untrack config");
        sandbox.assert_file("config", b"uncommitted unique bytes\n");
        sandbox.reject("rm config");
        sandbox.assert_file("config", b"uncommitted unique bytes\n");
        sandbox.run("untrack --force config");
        sandbox.assert_file("config", b"base\n");
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
        sandbox.clean_base();
    }

    #[test]
    fn unrelated_staged_and_unstaged_base_changes_survive_ownership_and_detach() {
        let sandbox = Sandbox::new(&[
            ("config", b"base\n"),
            ("staged", b"base\n"),
            ("local", b"base\n"),
        ])
        .initialized();
        sandbox.write("staged", b"staged content\n");
        git_ok(&sandbox.root, "add staged");
        sandbox.write("local", b"unstaged content\n");
        let index_before = git_ok(&sandbox.root, "show :staged");
        sandbox.own_file("config", b"owned\n");
        sandbox.run("detach");
        sandbox.assert_file("config", b"base\n");
        assert_eq!(git_ok(&sandbox.root, "show :staged"), index_before);
        sandbox.assert_file("local", b"unstaged content\n");
        sandbox.run("attach");
        sandbox.run("untrack config");
        assert_eq!(git_ok(&sandbox.root, "show :staged"), index_before);
        sandbox.assert_file("local", b"unstaged content\n");
    }

    #[test]
    fn staged_ownership_target_is_rejected_without_changing_index_or_file() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]).initialized();
        sandbox.write("config", b"staged bytes\n");
        git_ok(&sandbox.root, "add config");
        let index_before = git_ok(&sandbox.root, "ls-files --stage");
        sandbox.reject("add config");
        assert_eq!(git_ok(&sandbox.root, "ls-files --stage"), index_before);
        sandbox.assert_file("config", b"staged bytes\n");
    }

    #[test]
    fn attach_dry_run_is_read_only_and_refuses_dirty_unless_forced() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]).initialized();
        sandbox.write("config", b"owned\n");
        sandbox.write("added", b"added bytes\n");
        sandbox.run("add config added");
        sandbox.run("commit -m own");
        sandbox.write("config", b"unexpected local bytes\n");
        fs::remove_file(sandbox.root.join("added")).unwrap();
        sandbox.cli("attach --dry-run", 4);
        sandbox.assert_file("config", b"unexpected local bytes\n");
        assert!(!sandbox.root.join("added").exists());
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
        sandbox.cli("attach", 1);
        sandbox.assert_file("config", b"unexpected local bytes\n");
        sandbox.run("attach --force");
        sandbox.assert_file("config", b"owned\n");
        sandbox.assert_file("added", b"added bytes\n");
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
        sandbox.cli("attach --dry-run", 0);
        sandbox.clean_base();
    }

    #[test]
    fn detach_preserves_fresh_edits_and_missing_content_is_not_committed_as_deletion() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]).initialized();
        sandbox.write("config", b"owned\n");
        sandbox.write("added", b"recover me\n");
        sandbox.run("add config added");
        sandbox.run("commit -m own");
        fs::remove_file(sandbox.root.join("added")).unwrap();
        sandbox.write("config", b"fresh uncommitted bytes\n");
        sandbox.run("commit -m 'update config'");
        assert_eq!(sandbox.overlay("show HEAD:added"), b"recover me\n");
        sandbox.write("config", b"newer uncommitted bytes\n");
        sandbox.run("detach");
        sandbox.assert_file("config", b"base\n");
        sandbox.run("detach");
        sandbox.run("attach");
        sandbox.assert_file("config", b"newer uncommitted bytes\n");
        sandbox.assert_file("added", b"recover me\n");
        sandbox.clean_base();
    }

    #[test]
    fn literal_paths_exact_ignore_patterns_symlinks_and_executable_modes_round_trip() {
        let sandbox = Sandbox::new(&[("tracked\nname", b"base\n")]).initialized();
        for path in ["dir/.hidden", "dir/a*b[1]", "dir/space tab\t", "-option"] {
            sandbox.write(path, path.as_bytes());
        }
        sandbox.write("tracked\nname", b"override\n");
        sandbox.write("run.sh", b"#!/bin/sh\nexit 0\n");
        sandbox.chmod("run.sh", 0o755);
        symlink("not-existing-target", sandbox.root.join("link")).unwrap();
        sandbox.run(&[
            "add",
            "dir",
            "run.sh",
            "link",
            "tracked\nname",
            "--",
            "-option",
        ]);
        sandbox.write("dir/axxb1", b"must remain visible\n");
        let status = git_ok(&sandbox.root, "status --porcelain=v1 --untracked-files=all");
        assert!(String::from_utf8_lossy(&status).contains("dir/axxb1"));
        sandbox.run("commit -m 'special files'");
        sandbox.run("detach");
        assert!(!sandbox.root.join("run.sh").exists());
        sandbox.run("attach");
        assert_eq!(
            fs::read_link(sandbox.root.join("link")).unwrap(),
            Path::new("not-existing-target")
        );
        assert_ne!(sandbox.mode("run.sh") & 0o111, 0);
        sandbox.assert_file("tracked\nname", b"override\n");
    }

    #[test]
    fn path_escape_metadata_and_unrepresentable_added_names_are_rejected() {
        let sandbox = Sandbox::new(&[]).initialized();
        let outside = sandbox.temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        write(&outside, "secret", b"untouched\n");
        symlink(&outside, sandbox.root.join("escape")).unwrap();
        sandbox.reject("add escape/secret");
        sandbox.reject("add ../outside/secret");
        sandbox.reject("add .git/config");
        sandbox.reject("add .overgit/manifest.json");
        sandbox.write("bad\nname", b"bytes\n");
        sandbox.reject(&["add", "bad\nname"]);
        assert_file(&outside, "secret", b"untouched\n");
    }

    #[test]
    fn invalid_batch_is_validated_before_any_ownership_change() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]).initialized();
        sandbox.write("config", b"personal\n");
        let manifest = sandbox.read(".overgit/manifest.json");
        sandbox.reject("add config .git/config");
        assert_eq!(sandbox.read(".overgit/manifest.json"), manifest);
        sandbox.assert_file("config", b"personal\n");
        assert!(!git_ok(&sandbox.root, "ls-files -v config").starts_with(b"S "));
    }

    #[test]
    fn sparse_and_busy_base_refuse_mutation_while_status_remains_available() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]).initialized();
        sandbox.write("config", b"personal\n");
        git_ok(&sandbox.root, "config core.sparseCheckout true");
        sandbox.reject("add config");
        git_ok(&sandbox.root, "config core.sparseCheckout false");
        write(
            &sandbox.root,
            ".git/MERGE_HEAD",
            b"0000000000000000000000000000000000000000\n",
        );
        sandbox.reject("add config");
        sandbox.run("status");
        sandbox.assert_file("config", b"personal\n");
    }

    #[test]
    fn clean_three_way_merge_keeps_both_sides_and_advances_fork() {
        let sandbox = Sandbox::new(&[("config", b"one\ntwo\nthree\nfour\nfive\n")]).initialized();
        sandbox.commit_file("config", b"mine\ntwo\nthree\nfour\nfive\n", "own");
        sandbox.upstream(&[("config", Some(b"one\ntwo\nthree\nfour\nupstream\n"))]);
        sandbox.cli("sync --dry-run", 4);
        sandbox.assert_file("config", b"mine\ntwo\nthree\nfour\nfive\n");
        sandbox.run("sync");
        sandbox.assert_file("config", b"mine\ntwo\nthree\nfour\nupstream\n");
        sandbox.cli("sync --dry-run", 0);
        sandbox.clean_base();
    }

    #[test]
    fn sync_conflicts_do_not_block_other_paths_and_resolve_rejects_markers() {
        let sandbox = Sandbox::new(&[
            ("conflict", b"base\n"),
            ("clean", b"one\ntwo\nthree\nfour\nfive\n"),
        ])
        .initialized();
        sandbox.write("conflict", b"mine\n");
        sandbox.write("clean", b"mine\ntwo\nthree\nfour\nfive\n");
        sandbox.run("add conflict clean");
        sandbox.run("commit -m own");
        sandbox.upstream(&[
            ("conflict", Some(b"upstream\n")),
            ("clean", Some(b"one\ntwo\nthree\nfour\nupstream\n")),
        ]);
        sandbox.cli("sync --style diff3", 3);
        assert!(String::from_utf8_lossy(&sandbox.read("conflict")).contains("<<<<<<<"));
        sandbox.assert_file("clean", b"mine\ntwo\nthree\nfour\nupstream\n");
        sandbox.reject("resolve conflict");
        sandbox.reject("commit -m 'must refuse'");
        sandbox.run("status");
        sandbox.write("conflict", b"hand resolved\n");
        let resolved = sandbox.run("resolve conflict");
        assert!(resolved.stdout_text().contains("sync complete"));
        sandbox.run("commit -m merged");
        sandbox.clean_base();
    }

    #[test]
    fn sync_abort_restores_pre_sync_uncommitted_work_and_index_exactly() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]).initialized();
        sandbox.commit_file("config", b"owned\n", "own");
        sandbox.upstream(&[("config", Some(b"upstream\n"))]);
        sandbox.write("config", b"uncommitted before sync\n");
        let manifest_before = sandbox.read(".overgit/manifest.json");
        let index_before = sandbox.overlay("ls-files --stage -z");
        sandbox.cli("sync", 3);
        sandbox.write("config", b"partial conflict edit\n");
        sandbox.run("sync --abort");
        sandbox.assert_file("config", b"uncommitted before sync\n");
        assert_eq!(sandbox.read(".overgit/manifest.json"), manifest_before);
        assert_eq!(sandbox.overlay("ls-files --stage -z"), index_before);
        sandbox.clean_base();
    }

    #[test]
    fn upstream_deletion_collision_and_binary_conflict_require_explicit_decisions() {
        let sandbox =
            Sandbox::new(&[("deleted", b"base\n"), ("binary", b"base\0bytes")]).initialized();
        sandbox.write("deleted", b"mine\n");
        sandbox.write("binary", b"mine\0bytes");
        sandbox.write("collision", b"mine added\n");
        sandbox.run("add deleted binary collision");
        sandbox.run("commit -m own");
        sandbox.upstream(&[
            ("deleted", None),
            ("binary", Some(b"upstream\0bytes")),
            ("collision", Some(b"upstream added\n")),
        ]);
        sandbox.cli("sync", 3);
        sandbox.assert_file("binary", b"mine\0bytes");
        sandbox.cli("resolve --keep deleted", 3);
        sandbox.cli("resolve --take-upstream binary", 3);
        sandbox.run("resolve --drop collision");
        sandbox.assert_file("deleted", b"mine\n");
        sandbox.assert_file("binary", b"upstream\0bytes");
        sandbox.assert_file("collision", b"upstream added\n");
        let list = sandbox.run("list --kind add").stdout;
        assert!(String::from_utf8_lossy(&list).contains("deleted"));
        sandbox.clean_base();
    }

    #[test]
    fn whiteouts_survive_upstream_changes_and_disappear_after_upstream_deletion() {
        let sandbox = Sandbox::new(&[("hidden", b"base\n")]).initialized();
        sandbox.run("rm hidden");
        sandbox.run("commit -m hide");
        sandbox.upstream(&[("hidden", Some(b"upstream\n"))]);
        sandbox.run("sync");
        assert!(!sandbox.root.join("hidden").exists());
        sandbox.upstream(&[("hidden", None)]);
        sandbox.run("sync");
        assert!(!sandbox.root.join("hidden").exists());
        assert!(!sandbox.run("list").stdout_text().contains("hidden"));
        sandbox.clean_base();
    }

    #[test]
    fn local_clone_round_trip_push_fetch_pull_and_failed_git_exit_status() {
        let sandbox = Sandbox::new(&[("config", b"base\n"), ("hidden", b"base\n")]);
        let overlay_remote = sandbox.init_remote();
        sandbox.write("config", b"mine\n");
        sandbox.write("added", b"mine added\n");
        sandbox.run("add config added");
        sandbox.run("rm hidden");
        sandbox.run("commit -m own");
        sandbox.run("push -u origin main");
        let cloned = sandbox.temporary.path().join("cloned");
        let clone_arguments = [
            "clone",
            overlay_remote.to_str().unwrap(),
            cloned.to_str().unwrap(),
            "--base",
            sandbox.root.to_str().unwrap(),
        ];
        cli_code(sandbox.temporary.path(), &clone_arguments, 0);
        assert_file(&cloned, "config", b"mine\n");
        assert_file(&cloned, "added", b"mine added\n");
        assert!(!cloned.join("hidden").exists());
        cli_code(sandbox.temporary.path(), &clone_arguments, 0);
        cli_code(&cloned, "fetch", 0);
        sandbox.write("config", b"published update\n");
        sandbox.run("commit -m update");
        sandbox.run("push");
        cli_code(&cloned, "pull --ff-only", 0);
        assert_file(&cloned, "config", b"published update\n");
        write(&cloned, "config", b"uncommitted after pull\n");
        let absent_remote = sandbox.temporary.path().join("absent-remote.git");
        cli_code(
            &cloned,
            &[
                "git",
                "remote",
                "set-url",
                "origin",
                absent_remote.to_str().unwrap(),
            ],
            0,
        );
        let failed = cli(&cloned, "pull --ff-only");
        assert!(!failed.status.success());
        assert_file(&cloned, "config", b"uncommitted after pull\n");
        sandbox.reject("git definitely-not-a-git-command");
    }

    #[test]
    fn clone_into_existing_base_refuses_dirty_and_overwrites_clean_base_without_force() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]);
        sandbox.init();
        sandbox.commit_file("config", b"mine\n", "own");
        let other = sandbox.temporary.path().join("other");
        clone_base(sandbox.temporary.path(), &sandbox.root, &other);
        write(&other, "config", b"existing uncommitted bytes\n");
        cli_code(
            &other,
            &[
                "clone",
                sandbox.root.join(".overgit/gitdir").to_str().unwrap(),
            ],
            1,
        );
        assert_file(&other, "config", b"existing uncommitted bytes\n");
        assert!(!other.join(".overgit/local/backups").exists());
        // Once base file is clean, clone/attach installs overlay without requiring --force.
        write(&other, "config", b"base\n");
        cli_code(
            &other,
            &[
                "clone",
                sandbox.root.join(".overgit/gitdir").to_str().unwrap(),
            ],
            0,
        );
        assert_file(&other, "config", b"mine\n");
        assert!(!other.join(".overgit/local/backups").exists());
    }

    #[test]
    fn linked_worktrees_share_history_and_excludes_but_refuse_dirty_removal() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]).initialized();
        sandbox.write("config", b"mine\n");
        sandbox.write("primary-added", b"primary\n");
        sandbox.run("add config primary-added");
        sandbox.run("commit -m own");
        let linked = sandbox.temporary.path().join("linked");
        sandbox.run(&["worktree", "add", linked.to_str().unwrap(), "-b", "linked"]);
        assert_file(&linked, "config", b"mine\n");
        assert_file(&linked, "primary-added", b"primary\n");
        write(&linked, "linked-added", b"linked\n");
        cli_code(&linked, "add linked-added", 0);
        git_ok(&sandbox.root, "check-ignore linked-added");
        sandbox.reject(&["worktree", "remove", linked.to_str().unwrap()]);
        assert!(linked.exists());
        cli_code(&linked, "commit -m 'linked additions'", 0);
        let list = sandbox.run("worktree list").stdout;
        assert!(String::from_utf8_lossy(&list).contains("linked"));
        sandbox.run(&["worktree", "remove", linked.to_str().unwrap()]);
        assert!(!linked.exists());
        assert!(
            !git(&sandbox.root, &["check-ignore", "linked-added"])
                .status
                .success()
        );
        sandbox.clean_base();
    }

    #[test]
    fn early_exit_hook_sees_applied_overlay_and_survives_exact_roundtrip() {
        let sandbox = Sandbox::new(&[]).initialized();
        sandbox.own_file("added", b"saved\n");
        let original = b"#!/bin/sh\ntest -e added || exit 9\nprintf '%s\\n' \"$3\" > hook-args\nexit 0 # no final newline";
        sandbox.write(".git/hooks/post-checkout", original);
        sandbox.run("hooks install");
        let installed = sandbox.read(".git/hooks/post-checkout");
        sandbox.run("hooks install");
        assert_eq!(installed, sandbox.read(".git/hooks/post-checkout"));
        fs::remove_file(sandbox.root.join("added")).unwrap();
        git_ok(&sandbox.root, "checkout -b next");
        sandbox.assert_file("added", b"saved\n");
        sandbox.assert_file("hook-args", b"1\n");
        sandbox.run("hooks uninstall");
        assert_eq!(sandbox.read(".git/hooks/post-checkout"), original);
        sandbox.run("hooks uninstall");
        assert_eq!(sandbox.read(".git/hooks/post-checkout"), original);
    }

    #[test]
    fn hook_prefix_keeps_startup_and_user_traps_in_one_shell() {
        let sandbox = Sandbox::new(&[]).initialized();
        sandbox.own_file("added", b"saved\n");
        let hook = ".git/hooks/post-checkout";
        write(
            &sandbox.root,
            "startup",
            b"echo startup >> startup-count\ntrap 'echo old >> trap-log' EXIT\n",
        );
        sandbox.write(hook, b"#!/bin/bash -eu\ntrap 'echo user >> trap-log' EXIT\ntest -e added\necho user-edit > added\nexit 6\n");
        sandbox.run("hooks install");
        fs::remove_file(sandbox.root.join("added")).unwrap();
        let output = isolated(Command::new(format!("./{hook}")).current_dir(&sandbox.root))
            .env("BASH_ENV", sandbox.root.join("startup"))
            .args(["old", "new", "1"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(6), "{}", output.stderr_text());
        sandbox.assert_file("startup-count", b"startup\n");
        sandbox.assert_file("trap-log", b"user\n");
        sandbox.assert_file("added", b"user-edit\n");
    }

    #[test]
    fn hook_apply_failure_does_not_replace_user_exit_status() {
        let sandbox = Sandbox::new(&[]).initialized();
        let hook = ".git/hooks/post-checkout";
        write(
            &sandbox.root,
            hook,
            b"#!/bin/sh -eu\necho ran > user-ran\nexit 5\n",
        );
        sandbox.run("hooks install");
        write(
            &sandbox.root,
            ".overgit/manifest.json",
            b"invalid manifest\n",
        );
        let output = isolated(Command::new(format!("./{hook}")).current_dir(&sandbox.root))
            .args(["old", "new", "1"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(5));
        sandbox.assert_file("user-ran", b"ran\n");
        assert!(
            !output.stderr.is_empty(),
            "apply failure should remain visible"
        );
    }

    #[test]
    fn hooks_roundtrip_shebangless_empty_and_legacy_content() {
        let sandbox = Sandbox::new(&[]).initialized();
        let hook = ".git/hooks/post-checkout";
        for original in [
            "",
            "#!/bin/sh",
            "exit 0 # final comment",
            "#!/bin/sh\necho user-hook >/dev/null\n",
            "#!/bin/sh\nexit 0\n",
        ] {
            sandbox.write(hook, original.as_bytes());
            sandbox.run("hooks install");
            let installed = sandbox.read(hook);
            if original.contains("echo user-hook") {
                assert!(String::from_utf8_lossy(&installed).contains("echo user-hook"));
            }
            sandbox.run("hooks install");
            assert_eq!(sandbox.read(hook), installed);
            sandbox.run("hooks uninstall");
            assert_eq!(sandbox.read(hook), original.as_bytes());
        }
        sandbox.write(hook, b"#!/bin/sh");
        sandbox.run("hooks install");
        let mut edited = sandbox.read(hook);
        edited.extend_from_slice(b"echo user-edit\n");
        sandbox.write(hook, &edited);
        sandbox.run("hooks uninstall");
        assert_eq!(sandbox.read(hook), b"#!/bin/sh\necho user-edit\n");
        let original = "#!/bin/sh\nexit 0\n";
        sandbox.write(hook, format!("{original}# BEGIN overgit managed hook\necho unreachable\n# END overgit managed hook\n").as_bytes());
        sandbox.run("hooks install");
        assert!(
            !String::from_utf8(sandbox.read(hook))
                .unwrap()
                .contains("unreachable")
        );
        sandbox.run("hooks uninstall");
        assert_eq!(sandbox.read(hook), original.as_bytes());
    }

    #[test]
    fn hook_chaining_preserves_shell_options_status_arguments_stdin_and_traps() {
        let sandbox = Sandbox::new(&[]).initialized();
        sandbox.overlay("config user.name 'Hook Test'");
        sandbox.own_file("added", b"saved\n");
        git_ok(&sandbox.root, "config core.hooksPath 'hooks with spaces'");
        let hook = "hooks with spaces/post-rewrite";
        for (original, expected) in [
            (
                "#!/bin/sh -eu\nprintf '%s\\n' \"$0\" \"$@\" > hook-args\ncat > hook-input\ntrap 'echo trapped > hook-trap' EXIT\nfalse\necho bad > hook-after\n",
                1,
            ),
            (
                "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\" > hook-args\ncat > hook-input\nexec sh -c 'exit 7'\n",
                7,
            ),
            (
                "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\" > hook-args\ncat > hook-input\ncat <<'END' > hook-heredoc\nbody ( text\nEND\nexit 3",
                3,
            ),
        ] {
            sandbox.write(hook, original.as_bytes());
            sandbox.run("hooks install");
            fs::remove_file(sandbox.root.join("added")).unwrap();
            let output = with_input(
                sandbox
                    .command(&format!("./{hook}"))
                    .args(["amend", "argument with spaces"]),
                b"rewrite input\nsecond line\n",
            );
            assert_eq!(
                output.status.code(),
                Some(expected),
                "{}",
                output.stderr_text()
            );
            sandbox.assert_file("added", b"saved\n");
            sandbox.assert_file("hook-input", b"rewrite input\nsecond line\n");
            assert_eq!(
                sandbox.read("hook-args"),
                format!("./{hook}\namend\nargument with spaces\n").as_bytes()
            );
            assert!(!sandbox.root.join("hook-after").exists());
            sandbox.run("hooks uninstall");
            assert_eq!(sandbox.read(hook), original.as_bytes());
        }
        sandbox.assert_file("hook-trap", b"trapped\n");
        sandbox.assert_file("hook-heredoc", b"body ( text\n");
    }

    #[test]
    fn doctor_repairs_missing_content_and_owned_flags_without_losing_ordinary_edits() {
        let sandbox = Sandbox::new(&[("config", b"base\n"), ("unowned", b"base\n")]).initialized();
        sandbox.write("config", b"mine\n");
        sandbox.write("added", b"recover\n");
        sandbox.run("add config added");
        sandbox.run("commit -m own");
        sandbox.write("config", b"ordinary uncommitted edit\n");
        git_ok(&sandbox.root, "update-index --no-skip-worktree config");
        git_ok(&sandbox.root, "update-index --skip-worktree unowned");
        fs::remove_file(sandbox.root.join("added")).unwrap();
        sandbox.cli("doctor", 4);
        sandbox.cli("doctor --fix", 4);
        sandbox.assert_file("config", b"ordinary uncommitted edit\n");
        sandbox.assert_file("added", b"recover\n");
        assert!(git_ok(&sandbox.root, "ls-files -v config").starts_with(b"S "));
        assert!(git_ok(&sandbox.root, "ls-files -v unowned").starts_with(b"S "));
    }

    #[test]
    fn malformed_manifest_does_not_become_an_empty_overlay() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]).initialized();
        sandbox.commit_file("config", b"mine\n", "own");
        sandbox.write(".overgit/manifest.json", b"{ invalid json");
        sandbox.reject("attach");
        sandbox.assert_file("config", b"mine\n");
        sandbox.run("doctor --fix");
        sandbox.assert_file("config", b"mine\n");
        assert!(sandbox.run("list").stdout_text().contains("config"));
    }

    #[test]
    fn ambient_git_context_cannot_redirect_overgit_to_another_repository() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]);
        let other = Sandbox::new(&[("secret", b"outside\n")]);
        let before = git_ok(&other.root, "ls-files --stage");
        let output =
            isolated(Command::new(env!("CARGO_BIN_EXE_overgit")).current_dir(&sandbox.root))
                .env("GIT_DIR", other.root.join(".git"))
                .env("GIT_WORK_TREE", &other.root)
                .env("GIT_INDEX_FILE", other.root.join(".git/index"))
                .args(["init"])
                .output()
                .unwrap();
        output.assert_success();
        assert!(sandbox.root.join(".overgit/gitdir").exists());
        assert!(!other.root.join(".overgit").exists());
        assert_eq!(git_ok(&other.root, "ls-files --stage"), before);
    }

    #[test]
    fn attach_force_removes_obstructing_directory_without_backups() {
        let sandbox = Sandbox::new(&[]);
        sandbox.init();
        sandbox.commit_file("owned", b"overlay content\n", "own");
        fs::remove_file(sandbox.root.join("owned")).unwrap();
        sandbox.write("owned/nested/valuable", b"directory data\n");
        sandbox.reject("attach");
        sandbox.assert_file("owned/nested/valuable", b"directory data\n");
        sandbox.run("attach --force");
        sandbox.assert_file("owned", b"overlay content\n");
        assert!(!sandbox.root.join(".overgit/local/backups").exists());
    }

    #[test]
    fn submodule_contents_are_rejected_without_touching_the_submodule() {
        let sandbox = Sandbox::new(&[]);
        let source = sandbox.temporary.path().join("submodule-source");
        fs::create_dir(&source).unwrap();
        git_ok(&source, "init --initial-branch=main");
        write(&source, "tracked", b"submodule bytes\n");
        git_ok(&source, "add --all");
        git_ok(&source, "commit -m submodule");
        git_ok(
            &sandbox.root,
            &["submodule", "add", source.to_str().unwrap(), "module"],
        );
        git_ok(&sandbox.root, "commit -m 'add submodule'");
        sandbox.init();
        sandbox.reject("add module/tracked");
        sandbox.run("add .");
        assert!(
            !sandbox
                .run("list --porcelain")
                .stdout_text()
                .contains("module/")
        );
        sandbox.assert_file("module/tracked", b"submodule bytes\n");
        sandbox.clean_base();
    }

    #[test]
    fn foreign_language_hooks_are_preserved_and_custom_hook_directory_is_supported() {
        let sandbox = Sandbox::new(&[]).initialized();
        git_ok(&sandbox.root, "config core.hooksPath custom-hooks");
        let original = b"#!/usr/bin/env python3\nprint('preserve me')\n";
        sandbox.write("custom-hooks/post-checkout", original);
        sandbox.run("hooks install");
        assert_eq!(sandbox.read("custom-hooks/post-checkout"), original);
        assert!(sandbox.root.join("custom-hooks/post-merge").exists());
        sandbox.run("hooks uninstall");
        assert_eq!(sandbox.read("custom-hooks/post-checkout"), original);
    }

    #[test]
    fn untrack_keep_file_unowns_an_add_and_preserves_its_bytes() {
        let sandbox = Sandbox::new(&[]).initialized();
        sandbox.own_file("keep", b"keep these bytes\n");
        sandbox.run("untrack --keep-file keep");
        sandbox.assert_file("keep", b"keep these bytes\n");
        assert!(
            !git(&sandbox.root, &["check-ignore", "keep"])
                .status
                .success()
        );
        assert!(
            String::from_utf8_lossy(&git_ok(
                &sandbox.root,
                "status --porcelain=v1 --untracked-files=all"
            ))
            .contains("keep")
        );
    }

    #[test]
    fn untrack_keep_file_preserves_an_add_that_upstream_now_tracks() {
        let sandbox = Sandbox::new(&[]);
        let root = &sandbox.root;
        sandbox.init();
        sandbox.own_file("config", b"personal\n");
        sandbox.upstream(&[("config", Some(b"new base\n"))]);
        assert_file(root, "config", b"personal\n");

        sandbox.run("untrack --keep-file config");
        assert_file(root, "config", b"personal\n");
        assert!(sandbox.run("list --porcelain").stdout.is_empty());
        assert_eq!(
            git_ok(root, "status --porcelain=v1 -- config"),
            b" M config\n"
        );
    }

    #[test]
    fn sync_only_leaves_other_paths_unchanged_and_keep_resolves_conflict() {
        let sandbox = Sandbox::new(&[("first", b"base\n"), ("second", b"base\n")]);
        sandbox.init();
        sandbox.write("first", b"first mine\n");
        sandbox.write("second", b"second mine\n");
        sandbox.run("add first second");
        sandbox.run("commit -m own");
        sandbox.upstream(&[
            ("first", Some(b"first upstream\n")),
            ("second", Some(b"second upstream\n")),
        ]);
        sandbox.cli("sync --only first", 3);
        sandbox.assert_file("second", b"second mine\n");
        sandbox.run("resolve --keep first");
        sandbox.assert_file("first", b"first mine\n");
        sandbox.cli("sync --only first --dry-run", 0);
        sandbox.cli("sync --dry-run", 4);
    }

    #[test]
    fn status_omits_unchanged_owned_paths_unless_requested() {
        let sandbox = Sandbox::new(&[("hidden", b"base"), ("edited", b"base")]).initialized();
        sandbox.run("rm hidden");
        sandbox.run("add edited");
        sandbox.run("commit -m overlay");
        sandbox.write("edited", b"dirty");
        for args in [vec!["status"], vec!["status", "--short"]] {
            let output = String::from_utf8(sandbox.run(&args).stdout).unwrap();
            assert!(!output.contains("hidden"), "{output}");
            assert!(output.contains("edited"), "{output}");
            assert!(output.contains("modified"), "{output}");
        }
        let all_output = String::from_utf8(sandbox.run(&["status", "--all"]).stdout).unwrap();
        assert!(all_output.contains("hidden"), "{all_output}");
        let porcelain_output =
            String::from_utf8(sandbox.run(&["status", "--porcelain"]).stdout).unwrap();
        assert!(
            porcelain_output.contains("\"hidden\""),
            "{porcelain_output}"
        );
    }

    #[test]
    fn inspection_commands_work_from_subdirectories_and_global_directory_flag() {
        let sandbox =
            Sandbox::new(&[("config", b"base\n"), ("nested/base", b"base\n")]).initialized();
        sandbox.write("nested/owned", b"mine\n");
        cli_code(&sandbox.root.join("nested"), "add owned", 0);
        let list = sandbox.run("list --porcelain").stdout;
        assert!(
            list.windows(b"nested/owned".len())
                .any(|window| window == b"nested/owned")
        );
        let which = cli_code(&sandbox.root.join("nested"), "which owned", 0);
        assert!(which.stdout_text().contains("overlay"));
        sandbox.run("status --short");
        sandbox.run("status --porcelain");
        cli_code(
            sandbox.temporary.path(),
            &["-C", sandbox.root.to_str().unwrap(), "list"],
            0,
        );
        sandbox.run("commit -m nested");
        let log = sandbox.run("log --oneline").stdout;
        assert!(String::from_utf8_lossy(&log).contains("nested"));
        sandbox.write("nested/owned", b"edited\n");
        assert!(sandbox.run("diff").stdout_text().contains("edited"));
    }
    #[test]
    fn installed_hooks_reapply_missing_overlay_files_after_base_checkout() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]).initialized();
        sandbox.commit_file("added", b"restore through hook\n", "own");
        sandbox.run("hooks install");
        fs::remove_file(sandbox.root.join("added")).unwrap();
        git_ok(&sandbox.root, "checkout --detach HEAD");
        sandbox.assert_file("added", b"restore through hook\n");
        sandbox.clean_base();
    }

    #[test]
    fn status_reports_fetched_base_changes_that_would_block_a_pull() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]);
        let remote = sandbox.temporary.path().join("base-remote.git");
        git_ok(
            sandbox.temporary.path(),
            &[
                "clone",
                "--bare",
                sandbox.root.to_str().unwrap(),
                remote.to_str().unwrap(),
            ],
        );
        git_ok(
            &sandbox.root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git_ok(&sandbox.root, "fetch origin");
        git_ok(&sandbox.root, "branch --set-upstream-to=origin/main main");
        sandbox.init();
        sandbox.commit_file("config", b"mine\n", "own");
        let writer = sandbox.temporary.path().join("writer");
        clone_base(sandbox.temporary.path(), &remote, &writer);
        write(&writer, "config", b"upstream\n");
        git_ok(&writer, "commit -am upstream");
        git_ok(&writer, "push");
        git_ok(&sandbox.root, "fetch origin");
        let report = sandbox.run("status --porcelain").json();
        assert_eq!(report["base"]["behind"], 1);
        assert_eq!(report["pull_blocked"], serde_json::json!(["config"]));
        sandbox.assert_file("config", b"mine\n");
    }
    #[test]
    fn conflicting_overlay_pull_writes_markers_and_keeps_head_index_and_base_clean() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]);
        let remote = sandbox.init_remote();
        sandbox.commit_file("config", b"initial overlay\n", "initial");
        sandbox.run("push -u origin main");
        let other = sandbox.clone_overlay(&remote);
        write(&other, "config", b"remote conflicting commit\n");
        cli_code(&other, "commit -m 'remote change'", 0);
        cli_code(&other, "push", 0);
        sandbox.write("config", b"local conflicting commit\n");
        sandbox.run("commit -m 'local change'");
        let head_before = sandbox.overlay("rev-parse HEAD");
        let index_before = sandbox.overlay("ls-files --stage -z");
        let manifest_before = sandbox.read(".overgit/manifest.json");
        let base_index_before = git_ok(&sandbox.root, "ls-files --stage -z");
        sandbox.cli("pull --no-rebase origin main", 3);
        assert_eq!(sandbox.overlay("rev-parse HEAD"), head_before);
        assert_eq!(sandbox.overlay("ls-files --stage -z"), index_before);
        assert!(String::from_utf8_lossy(&sandbox.read("config")).contains("<<<<<<<"));
        assert_eq!(sandbox.read(".overgit/manifest.json"), manifest_before);
        assert_eq!(
            git_ok(&sandbox.root, "ls-files --stage -z"),
            base_index_before
        );
        assert!(!sandbox.root.join(".overgit/gitdir/MERGE_HEAD").exists());
        sandbox.clean_base();
        sandbox.run("pull --abort");
        sandbox.assert_file("config", b"local conflicting commit\n");
        sandbox.clean_base();
    }

    #[test]
    fn pending_upstream_deletion_keeps_overlay_bytes_out_of_base_add_all() {
        let sandbox = Sandbox::new(&[("config", b"base\n")]);
        sandbox.init();
        sandbox.commit_file("config", b"mine\n", "own");
        sandbox.upstream(&[("config", None)]);
        sandbox.cli("sync", 3);
        sandbox.assert_file("config", b"mine\n");
        git_ok(&sandbox.root, "add --all");
        assert!(git_ok(&sandbox.root, "diff --cached --name-only").is_empty());
        sandbox.clean_base();
        sandbox.run("resolve --keep config");
        sandbox.clean_base();
    }

    #[test]
    fn detach_uses_base_checkout_filters_for_autocrlf_content() {
        let sandbox = Sandbox::new(&[("config", b"base\nsecond\n")]);
        git_ok(&sandbox.root, "config core.autocrlf true");
        // Materialize exactly what the base's checkout considers pristine.
        fs::remove_file(sandbox.root.join("config")).unwrap();
        git_ok(&sandbox.root, "checkout -- config");
        sandbox.assert_file("config", b"base\r\nsecond\r\n");
        sandbox.init();
        sandbox.commit_file("config", b"mine\r\nsecond\r\n", "own");
        sandbox.run("detach");
        sandbox.assert_file("config", b"base\r\nsecond\r\n");
        assert!(git_ok(&sandbox.root, "status --porcelain=v1").is_empty());
        sandbox.run("attach");
        sandbox.assert_file("config", b"mine\r\nsecond\r\n");
    }
}
