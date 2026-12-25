mod support;
#[cfg(test)]
mod tests {
    use crate::support::OutputExt as _;
    use crate::support::assert_file;
    use crate::support::row;
    use serde_json::json;
    use std::fs;

    use crate::support::{Sandbox, cli_code, content, git_ok, manifest, write};
    fn cloned_overlay(sandbox: &Sandbox) -> std::path::PathBuf {
        let remote = sandbox.init_remote();
        sandbox.overlay("config user.name 'Test User'");
        sandbox.overlay("config user.email test@example.com");
        sandbox.run("push -u origin main");

        let other = sandbox.clone_overlay(&remote);
        cli_code(&other, "git config user.name Other", 0);
        cli_code(&other, "git config user.email o@example.com", 0);
        other
    }

    #[test]
    fn mask_repair_and_untrack_preserve_work_and_index_without_backups() {
        let path = "rules/SPEC.md";
        for (rule, field, visible) in [
            ("rules", "opaque", "opaque-file-visible"),
            ("--pattern SPEC.md", "patterns", "pattern-file-visible"),
        ] {
            let repo = Sandbox::new(&[(path, b"original"), ("rules/nested/SPEC.md", b"second")])
                .initialized();
            let cmd = |verb: &str| format!("{verb} {rule}");
            repo.write("rules/local", b"untracked");
            repo.write(path, b"unstaged");
            repo.cli(cmd("rm").as_str(), 1);
            repo.assert_paths(&[path, "rules/nested/SPEC.md"], &[]);
            assert!(manifest(&repo.root).get(field).is_none());
            repo.git(&["add", path]);
            repo.cli(cmd("rm --force").as_str(), 1);
            repo.git(&["reset", "--", path]);
            repo.run(cmd("rm --force").as_str());
            repo.assert_paths(&[], &[path, "rules/nested/SPEC.md"]);
            repo.assert_file("rules/local", b"untracked");
            repo.cli("which rules/local", 1);
            repo.run("commit -m mask");
            // Dirty visible file under mask is refused by doctor --fix (not clobbered).
            repo.write(path, b"unexpected");
            repo.git(&["update-index", "--no-skip-worktree", path]);
            let problems = repo.cli("doctor --porcelain", 4).json();
            let vis = row(&problems, &json!({"code": visible, "path": path})).unwrap();
            assert_eq!(vis["fixable"], false, "{problems}");
            assert!(
                row(
                    &problems,
                    &json!({"code": "owned-skip-missing", "path": path})
                )
                .is_some(),
                "{problems}"
            );
            assert!(row(&problems, &json!({"code": if field == "opaque" { "opaque-directory" } else { "delete-pattern" }})).is_some());
            repo.write(".overgit/manifest.json", b"invalid");
            repo.cli("doctor --fix --rebuild", 4);
            let value = if field == "opaque" {
                "rules"
            } else {
                "SPEC.md"
            };
            assert_eq!(manifest(&repo.root)[field], json!([value]));
            // Dirty bytes were preserved rather than clobbered; clean base bytes get hidden by doctor --fix.
            repo.assert_file(path, b"unexpected");
            repo.write(path, b"original");
            repo.run("doctor --fix");
            repo.assert_paths(&[], &[path]);
            assert!(!repo.root.join(".overgit/local/backups").exists());
            repo.run("doctor");
            assert_eq!(repo.git("status --porcelain -uall"), b"?? rules/local\n");

            let staged = "rules/new/SPEC.md";
            repo.write(staged, b"staged base bytes");
            repo.git(&["add", staged]);
            for command in ["sync", "attach"] {
                repo.cli(command, 1);
            }
            let report = repo.cli("doctor --porcelain", 4).json();
            assert!(
                row(
                    &report,
                    &json!({"code": "base-index-divergence", "path": staged})
                )
                .is_some()
            );
            repo.cli("doctor --fix", 4);
            repo.assert_file(staged, b"staged base bytes");
            assert_eq!(repo.git("show :rules/new/SPEC.md"), b"staged base bytes");
            assert_eq!(
                repo.git("ls-files -v rules/new/SPEC.md"),
                b"H rules/new/SPEC.md\n"
            );
            repo.git("commit -m upstream");
            repo.run("sync");
            repo.assert_paths(&[], &[staged]);
            repo.write("rules/nested/SPEC.md", b"new edit");
            repo.cli(cmd("untrack").as_str(), 1);
            repo.assert_file("rules/nested/SPEC.md", b"new edit");
            repo.run(cmd("untrack --force").as_str());
            repo.assert_file("rules/nested/SPEC.md", b"second");
            repo.assert_file(staged, b"staged base bytes");
            repo.assert_file("rules/local", b"untracked");
            assert!(!repo.root.join(".overgit/local/backups").exists());
        }
    }

    #[test]
    fn fetching_new_base_files_honors_both_masks_when_attached() {
        for (rule, sync) in [
            ("rules", "sync --only rules"),
            ("--pattern SPEC.md", "sync"),
        ] {
            let repo = Sandbox::new(&[("rules/old", b"base")]).initialized();
            let writer = repo.temporary.path().join("upstream");
            crate::support::clone_base(&repo.root, &repo.root, &writer);
            repo.git(&["remote", "add", "origin", writer.to_str().unwrap()]);
            repo.git("fetch origin");
            repo.git("branch --set-upstream-to=origin/main");
            repo.run(format!("rm {rule}").as_str());
            repo.commit_file("rules/custom", b"my rules", "mask");
            for (path, pull) in [
                ("rules/first/SPEC.md", "base pull"),
                ("rules/nested/SPEC.md", "pull --ff-only"),
            ] {
                write(&writer, path, b"upstream spec");
                write(&writer, "pkg/code.rs", b"ordinary code");
                git_ok(&writer, "add --all");
                git_ok(&writer, "commit -m incoming");
                if pull == "base pull" {
                    repo.run(pull);
                } else {
                    repo.git(pull);
                    repo.assert_file(path, b"upstream spec");
                    repo.cli("sync --dry-run", 4);
                    repo.run(sync);
                    if rule == "rules" {
                        repo.assert_paths(&[], &["rules/nested"]);
                    }
                }
                repo.assert_paths(&[], &[path]);
                assert_eq!(
                    repo.git(&["ls-files", "-v", "--", path]),
                    format!("S {path}\n").as_bytes()
                );
                assert!(manifest(&repo.root)["entries"].get(path).is_none());
                repo.assert_file("pkg/code.rs", b"ordinary code");
                repo.assert_file("rules/custom", b"my rules");
                repo.run("sync --dry-run");
                repo.clean_base();
                repo.run("doctor");
            }
            repo.run("untrack --all");
            repo.assert_file("rules/nested/SPEC.md", b"upstream spec");
            repo.assert_paths(&[], &["rules/custom"]);
            repo.clean_base();
        }
    }

    #[test]
    fn overlay_pull_installs_and_releases_both_masks_against_the_local_base() {
        for (rule, field, value) in [
            ("dir", "opaque", "dir"),
            ("--pattern SPEC.md", "patterns", "SPEC.md"),
        ] {
            let repo = Sandbox::new(&[("dir/SPEC.md", b"base"), ("dir/nested/SPEC.md", b"nested")]);
            let remote = repo.init_remote();
            repo.run("push -u origin main");
            let reader = repo.clone_overlay(&remote);
            write(&reader, "dir/local/SPEC.md", b"local base");
            git_ok(&reader, "add dir/local/SPEC.md");
            git_ok(&reader, "commit -m local");
            repo.run(format!("rm {rule}").as_str());
            repo.commit_file("dir/mine", b"portable addition", "mask");
            repo.run("push");
            cli_code(&reader, "pull --ff-only", 0);
            for path in ["dir/SPEC.md", "dir/local/SPEC.md", "dir/nested/SPEC.md"] {
                assert!(!reader.join(path).exists());
            }
            assert_eq!(manifest(&reader)[field], json!([value]));
            assert_file(&reader, "dir/mine", b"portable addition");
            assert!(git_ok(&reader, "status --porcelain -uall").is_empty());
            repo.run(format!("untrack {rule}").as_str());
            if field == "patterns" {
                repo.run("untrack dir/mine");
            }
            repo.run("commit -m release");
            repo.run("push");
            cli_code(&reader, "pull --ff-only", 0);
            assert_file(&reader, "dir/local/SPEC.md", b"local base");
            assert_file(&reader, "dir/SPEC.md", b"base");
            assert_file(&reader, "dir/nested/SPEC.md", b"nested");
            assert!(manifest(&reader).get(field).is_none());
            assert!(!reader.join("dir/mine").exists());
            assert_eq!(
                git_ok(&reader, "ls-files -v -- dir/local/SPEC.md"),
                b"H dir/local/SPEC.md\n"
            );
            assert!(git_ok(&reader, "status --porcelain -uall").is_empty());
        }
    }

    #[test]
    fn pattern_rm_hides_matching_files_at_any_depth_and_restores() {
        let sandbox = Sandbox::new(&[
            ("SPEC.md", b"root spec\n"),
            ("a/SPEC.md", b"nested spec\n"),
            ("a/b/c/SPEC.md", b"deep spec\n"),
            ("docs/README.md", b"keep readme\n"),
            ("SPEC.md_other", b"keep similar name\n"),
        ]);
        let root = &sandbox.root;
        sandbox.init();
        sandbox.run("rm a/SPEC.md");
        write(root, "untracked/SPEC.md", b"untracked spec\n");

        // Run from a subdirectory to prove patterns are repository-wide.
        cli_code(&root.join("a"), "rm --pattern SPEC.md", 0);
        assert_eq!(manifest(root)["patterns"], json!(["SPEC.md"]));
        assert_eq!(manifest(root)["entries"], json!({}));
        sandbox.assert_paths(&[], &["SPEC.md", "a/SPEC.md", "a/b/c/SPEC.md"]);
        assert_file(root, "docs/README.md", b"keep readme\n");
        assert_file(root, "SPEC.md_other", b"keep similar name\n");
        assert_file(root, "untracked/SPEC.md", b"untracked spec\n");

        assert_eq!(
            sandbox.run("list --kind pattern --porcelain").stdout,
            b"pattern\tSPEC.md\0"
        );
        let which = cli_code(
            root,
            "which --porcelain a/SPEC.md docs/README.md untracked/SPEC.md",
            1,
        );
        assert_eq!(
        which.stdout,
        b"overlay\tpattern\ta/SPEC.md\0base\ttracked\tdocs/README.md\0base\tuntracked\tuntracked/SPEC.md\0"
    );

        let status = sandbox.run("status --porcelain").json();
        assert_eq!(status["patterns"], json!(["SPEC.md"]));
        let doctor = sandbox.run("doctor --porcelain").json();
        assert!(
            row(
                &doctor,
                &serde_json::json!({"code": "delete-pattern", "severity": "info"})
            )
            .is_some()
        );

        // Explicit replacement overrides the pattern rule.
        sandbox.own_file("a/SPEC.md", b"custom spec\n");
        sandbox.run("commit -m 'hide specs with one replacement'");
        assert_eq!(
            cli_code(root, "which --porcelain a/SPEC.md", 0).stdout,
            b"overlay\treplace\ta/SPEC.md\0"
        );

        sandbox.run("detach");
        assert_file(root, "SPEC.md", b"root spec\n");
        assert_file(root, "a/SPEC.md", b"nested spec\n");
        assert_file(root, "a/b/c/SPEC.md", b"deep spec\n");
        sandbox.run("attach");
        assert!(!root.join("SPEC.md").exists());
        assert_file(root, "a/SPEC.md", b"custom spec\n");
        assert!(!root.join("a/b/c/SPEC.md").exists());

        // Untracking a single replacement leaves the pattern active and re-hides the base file.
        sandbox.run("untrack a/SPEC.md");
        assert!(!root.join("a/SPEC.md").exists());
        let err = sandbox.cli("untrack a/SPEC.md", 1);
        assert!(err.stderr_text().contains("--pattern"));

        // Untracking the pattern keeps explicit overrides intact while restoring pattern-hidden files.
        sandbox.own_file("a/SPEC.md", b"custom spec\n");
        sandbox.run("untrack --pattern SPEC.md");
        assert!(manifest(root).get("patterns").is_none());
        assert_file(root, "SPEC.md", b"root spec\n");
        assert_file(root, "a/SPEC.md", b"custom spec\n");
        assert_file(root, "a/b/c/SPEC.md", b"deep spec\n");

        sandbox.run("untrack --all");
        fs::remove_dir_all(root.join("untracked")).unwrap();
        sandbox.clean_base();
    }

    #[test]
    fn pattern_syntax_covers_globs_anchors_doublestar_and_rejects_invalid() {
        let sandbox = Sandbox::new(&[
            ("SPEC.md", b"root\n"),
            ("sub/SPEC.md", b"sub\n"),
            ("docs/a.md", b"docs a\n"),
            ("docs/nested/b.md", b"docs b\n"),
            ("other/docs/c.md", b"other docs\n"),
            ("dir", b"file named dir\n"),
            ("tree/one", b"tree one\n"),
            ("tree/sub/two", b"tree two\n"),
            ("item1.txt", b"one\n"),
            ("itema.txt", b"alpha\n"),
            ("star*file", b"literal star\n"),
            ("item界", b"one Unicode scalar"),
            ("itemab", b"two Unicode scalars"),
            ("item/0", b"a slash is never consumed by a class"),
        ])
        .initialized();
        let root = &sandbox.root;
        // Each rule is evaluated against the whole fixture, including false positives.
        let universe = [
            "SPEC.md",
            "sub/SPEC.md",
            "docs/a.md",
            "docs/nested/b.md",
            "other/docs/c.md",
            "dir",
            "tree/one",
            "tree/sub/two",
            "item1.txt",
            "itema.txt",
            "star*file",
            "item界",
            "itemab",
            "item/0",
        ];
        for (rules, hidden) in [
            (&["/SPEC.md"][..], &["SPEC.md"][..]),
            (&["docs/*.md"], &["docs/a.md"]),
            (&["docs/**/*.md"], &["docs/a.md", "docs/nested/b.md"]),
            (&["dir/**", "tree/**"], &["tree/one", "tree/sub/two"]),
            (
                &["item[0-9].???", r"star\*file"],
                &["item1.txt", "star*file"],
            ),
            (&["item?"], &["item界"]),
            (&["item[.-0]0"], &[]),
        ] {
            let options = rules.iter().flat_map(|rule| ["--pattern", *rule]);
            let args: Vec<_> = ["rm"].into_iter().chain(options).collect();
            sandbox.run(&args);
            for file in universe {
                assert_eq!(
                    root.join(file).exists(),
                    !hidden.contains(&file),
                    "{rules:?} {file}"
                );
            }
            if let [rule] = rules {
                sandbox.run(&["untrack", "--pattern", rule]);
            } else {
                sandbox.run("untrack --all");
            }
            sandbox.assert_paths(&universe, &[]);
        }

        // Proactive rule with zero current matches succeeds and hides future upstream files.
        sandbox.run("rm --pattern FUTURE.md");
        assert_eq!(manifest(root)["patterns"], json!(["FUTURE.md"]));
        sandbox.upstream(&[("pkg/FUTURE.md", Some(b"later\n"))]);
        assert!(!root.join("pkg/FUTURE.md").exists());
        sandbox.run("untrack --pattern FUTURE.md");
        assert!(root.join("pkg/FUTURE.md").exists());

        // Invalid patterns are rejected without mutating manifest.
        for invalid in [
            "",
            "/",
            "!SPEC.md",
            "docs/",
            "../SPEC.md",
            "./SPEC.md",
            "a//b",
            ".git",
            ".overgit",
            "sub/.git",
            r"\.git",
            r"sub/\.git",
            r"\.overgit",
            r"/\.overgit",
            r"\.",
            r"\.\.",
            r"a/\.\./b",
            "[unclosed",
            "[z-a]",
            "trail\\",
        ] {
            sandbox.cli(&["rm", "--pattern", invalid], 1);
        }
        assert!(manifest(root).get("patterns").is_none());
        sandbox.clean_base();
    }

    #[test]
    fn pattern_overlapping_masks_resolve_drop_and_keep_file() {
        let sandbox = Sandbox::new(&[
            ("a/SPEC.md", b"a spec\n"),
            ("docs/SPEC.md", b"docs spec\n"),
            ("docs/guide.md", b"guide\n"),
        ]);
        let root = &sandbox.root;
        sandbox.init();
        sandbox.run("rm docs");
        sandbox.run("rm --pattern SPEC.md --pattern '*.md'");

        // Untracking SPEC.md keeps a/SPEC.md hidden under *.md and docs/SPEC.md hidden under docs.
        sandbox.run("untrack --pattern SPEC.md");
        sandbox.assert_paths(&[], &["a/SPEC.md", "docs/SPEC.md"]);
        // Untracking *.md exposes a/SPEC.md while keeping docs/SPEC.md hidden under opaque docs.
        sandbox.run("untrack --pattern '*.md'");
        assert_file(root, "a/SPEC.md", b"a spec\n");
        assert!(!root.join("docs/SPEC.md").exists());

        // Dropping an explicit addition collision under an active pattern hides the upstream file.
        sandbox.run("rm --pattern SPEC.md");
        sandbox.own_file("new/SPEC.md", b"my addition\n");
        sandbox.run("commit -m 'add custom spec'");
        sandbox.upstream(&[("new/SPEC.md", Some(b"upstream spec\n"))]);
        cli_code(root, "sync", 3);
        sandbox.write("new/SPEC.md", b"my uncommitted addition\n");
        sandbox.run("resolve --drop new/SPEC.md");
        assert!(!root.join("new/SPEC.md").exists());
        sandbox.clean_base();

        // untrack --keep-file preserves an untracked Add matching a pattern, and hides if tracked.
        sandbox.own_file("private/SPEC.md", b"private\n");
        sandbox.run("untrack --keep-file private/SPEC.md");
        assert_file(root, "private/SPEC.md", b"private\n");
        fs::remove_dir_all(root.join("private")).unwrap();

        sandbox.own_file("collide/SPEC.md", b"personal\n");
        sandbox.upstream(&[("collide/SPEC.md", Some(b"upstream\n"))]);
        sandbox.run("untrack --keep-file collide/SPEC.md");
        assert!(!root.join("collide/SPEC.md").exists());
        assert!(!root.join(".overgit/local/backups").exists());
        sandbox.clean_base();
    }

    #[test]
    fn pattern_manifest_rejects_invalid_and_redundant_whiteouts() {
        let sandbox = Sandbox::new(&[("a/SPEC.md", b"base\n")]);
        let root = &sandbox.root;
        sandbox.init();
        for invalid in [
            json!({"version":2,"entries":{},"patterns":["!SPEC.md"]}),
            json!({"version":2,"entries":{},"patterns":["docs/"]}),
            json!({"version":2,"entries":{},"patterns":["[unclosed"]}),
            json!({
                "version": 2,
                "entries": {
                    "a/SPEC.md": {"kind": "delete", "base": {"mode": "100644", "data": "YmFzZQo="}}
                },
                "patterns": ["SPEC.md"]
            }),
        ] {
            write(
                root,
                ".overgit/manifest.json",
                &serde_json::to_vec_pretty(&invalid).unwrap(),
            );
            sandbox.cli("list", 1);
            sandbox.cli("attach", 1);
        }
    }

    #[test]
    fn pattern_rm_preserves_explicit_add_and_override_and_is_idempotent() {
        let sandbox = Sandbox::new(&[("a/SPEC.md", b"base a\n"), ("b/SPEC.md", b"base b\n")]);
        let root = &sandbox.root;
        sandbox.init();
        write(root, "a/SPEC.md", b"my override\n");
        write(root, "notes/SPEC.md", b"my addition\n");
        sandbox.run("add a/SPEC.md notes/SPEC.md");
        sandbox.run("commit -m 'own two specs'");

        sandbox.run("rm --pattern SPEC.md");
        assert_file(root, "a/SPEC.md", b"my override\n");
        assert_file(root, "notes/SPEC.md", b"my addition\n");
        assert!(!root.join("b/SPEC.md").exists());

        // Repeating `rm --pattern` with an existing rule is a no-op and preserves replacements.
        let before = content(root, ".overgit/manifest.json");
        let again = sandbox.run("rm --pattern SPEC.md");
        assert!(again.stdout.is_empty());
        assert_eq!(content(root, ".overgit/manifest.json"), before);
        assert_file(root, "a/SPEC.md", b"my override\n");
        assert_file(root, "notes/SPEC.md", b"my addition\n");
        sandbox.clean_base();
    }

    #[test]
    fn staged_base_deletion_blocks_pattern_rm_and_pull() {
        let sandbox = Sandbox::new(&[("a/SPEC.md", b"base a\n"), ("keep.txt", b"keep\n")]);
        let root = &sandbox.root;
        let other = cloned_overlay(&sandbox);
        cli_code(&other, "rm --pattern SPEC.md", 0);
        cli_code(&other, "commit -m 'add pattern'", 0);
        cli_code(&other, "push", 0);

        git_ok(root, "rm a/SPEC.md");
        sandbox.cli("rm --pattern SPEC.md", 1);
        assert!(manifest(root).get("patterns").is_none());
        sandbox.cli("pull", 1);
        assert!(manifest(root).get("patterns").is_none());
    }

    #[test]
    fn pattern_handles_symlinks_rejects_submodules_and_preserves_case_variant_files() {
        let sandbox = Sandbox::new(&[("target.txt", b"target\n")]);
        let root = &sandbox.root;
        std::os::unix::fs::symlink("target.txt", root.join("SPEC.md")).unwrap();
        git_ok(root, "add SPEC.md");
        git_ok(root, "commit -m 'add symlink spec'");

        let sub_source = sandbox.temporary.path().join("sub-source");
        fs::create_dir(&sub_source).unwrap();
        git_ok(&sub_source, "init --initial-branch=main");
        git_ok(&sub_source, "config user.name 'Test User'");
        git_ok(&sub_source, "config user.email test@example.com");
        write(&sub_source, "file", b"sub\n");
        git_ok(&sub_source, "add --all");
        git_ok(&sub_source, "commit -m sub");
        git_ok(
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                sub_source.to_str().unwrap(),
                "vendor/mod",
            ],
        );
        git_ok(root, "commit -m 'add submodule'");

        sandbox.init();
        // Submodule match is rejected without touching it.
        sandbox.cli("rm --pattern mod", 1);
        assert!(root.join("vendor/mod/file").exists());

        // Symlink leaf is hidden without modifying its target, and restored as a symlink.
        sandbox.run("rm --pattern SPEC.md");
        assert!(!root.join("SPEC.md").exists());
        assert_file(root, "target.txt", b"target\n");

        // On case-insensitive filesystems, an untracked case-variant file is not deleted by doctor --fix.
        write(root, "probe_CASE", b"1");
        let case_insensitive = root.join("probe_case").exists();
        fs::remove_file(root.join("probe_CASE")).unwrap();
        if case_insensitive {
            write(root, "spec.md", b"untracked lowercase\n");
            let doctor = cli_code(root, "doctor --porcelain", 4);
            let problems = doctor.json();
            assert!(
                row(
                    &problems,
                    &serde_json::json!({"code": "path-case-mismatch", "path": "SPEC.md"})
                )
                .is_some()
            );
            cli_code(root, "doctor --fix", 4);
            assert_file(root, "spec.md", b"untracked lowercase\n");
            fs::remove_file(root.join("spec.md")).unwrap();
        }

        sandbox.run("untrack --pattern SPEC.md");
        assert!(
            fs::symlink_metadata(root.join("SPEC.md"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        sandbox.clean_base();
    }
}
