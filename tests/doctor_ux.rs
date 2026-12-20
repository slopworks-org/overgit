mod support;

#[cfg(test)]
mod tests {
    use crate::support::{OutputExt as _, Sandbox, clone_base, git_ok, row};
    use serde_json::Value;
    use std::{fs, path::PathBuf};

    fn assert_no_misleading_fix_hint(report: &Value) {
        for finding in report.as_array().unwrap() {
            if finding["fixable"] == false {
                let hint = finding["hint"].as_str().unwrap();
                assert!(
                    !hint.contains("run doctor --fix")
                        && !hint.contains("run overgit doctor --fix"),
                    "non-fixable finding {} has misleading hint: {hint:?}",
                    finding["code"]
                );
            }
        }
    }

    fn make_legacy_pair_with_locked_broken_worktree(sandbox: &Sandbox) -> PathBuf {
        sandbox.commit_file("owned.txt", b"overlay content\n", "own");
        let linked = sandbox.temporary.path().join("broken-linked");
        sandbox.run(&["worktree", "add", linked.to_str().unwrap(), "-b", "topic"]);
        let child_preferred = linked.join(".overgit/gitdir");
        let child_legacy = linked.join(".overgit/.git");
        let raw_gitfile = fs::read_to_string(&child_preferred).unwrap();
        let old_admin_dir = PathBuf::from(raw_gitfile.trim().strip_prefix("gitdir: ").unwrap());
        let id = old_admin_dir.file_name().unwrap().to_owned();

        fs::rename(
            sandbox.root.join(".overgit/gitdir"),
            sandbox.root.join(".overgit/.git"),
        )
        .unwrap();
        let new_admin_dir = sandbox.root.join(".overgit/.git/worktrees").join(&id);
        fs::rename(&child_preferred, &child_legacy).unwrap();
        fs::write(
            &child_legacy,
            format!("gitdir: {}\n", new_admin_dir.display()),
        )
        .unwrap();
        fs::write(
            new_admin_dir.join("gitdir"),
            format!("{}\n", child_legacy.canonicalize().unwrap().display()),
        )
        .unwrap();
        // Lock the overlay linked worktree before deleting its directory so migration is genuinely blocked.
        sandbox.run(&[
            "git",
            "worktree",
            "lock",
            "--reason",
            "keep",
            linked.join(".overgit").to_str().unwrap(),
        ]);
        fs::remove_dir_all(&linked).unwrap();
        linked
    }

    fn setup_upstream_changes(sandbox: &Sandbox, paths: &[&str]) {
        for path in paths {
            sandbox.write(path, b"base v1\n");
        }
        sandbox.commit_base(paths, "add base files");
        for path in paths {
            sandbox.write(path, b"overlay edit\n");
            sandbox.run(&["add", path]);
        }
        sandbox.run("commit -m own");

        let upstream = sandbox.temporary.path().join("upstream");
        clone_base(sandbox.temporary.path(), &sandbox.root, &upstream);
        for path in paths {
            fs::write(upstream.join(path), b"base v2\n").unwrap();
        }
        git_ok(&upstream, "add --all");
        git_ok(&upstream, "commit -m upstream");
        sandbox.git(&["remote", "add", "origin", upstream.to_str().unwrap()]);
        sandbox.git("fetch origin");
        sandbox.git("branch --set-upstream-to=origin/main main");
    }

    #[test]
    fn blocked_legacy_overlay_gitdir_gives_actionable_hint_and_clear_skip_reason() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        make_legacy_pair_with_locked_broken_worktree(&sandbox);

        let human = sandbox.cli("doctor", 4).stdout_text().into_owned();
        let human_flat = human.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(human.contains("warning: legacy-overlay-gitdir"), "{human}");
        assert!(!human_flat.contains("run doctor --fix"), "{human}");
        assert!(!human_flat.contains("run overgit doctor --fix"), "{human}");
        assert!(
            human_flat.contains("overgit git worktree unlock <path>")
                && human_flat.contains("overgit worktree prune")
                && human_flat.contains("then retry overgit doctor --fix"),
            "{human}"
        );

        let porcelain = sandbox.cli("doctor --porcelain", 4).json();
        let finding = row(
            &porcelain,
            &serde_json::json!({"code": "legacy-overlay-gitdir"}),
        )
        .unwrap();
        assert_eq!(finding["fixable"], false);
        assert_no_misleading_fix_hint(&porcelain);

        let fix_human = sandbox.cli("doctor --fix", 4).stdout_text().into_owned();
        assert!(
            fix_human.contains("fix: nothing to fix automatically"),
            "{fix_human}"
        );
        assert!(
            fix_human.contains(
                "skipped: legacy-overlay-gitdir \".overgit/.git\": blocked; see warning below"
            ),
            "{fix_human}"
        );
        // Blocker details appear once in warning:, not duplicated in skipped:.
        assert_eq!(
            fix_human.matches("is locked and unreachable").count(),
            1,
            "{fix_human}"
        );
        let fix_flat = fix_human.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(!fix_flat.contains("run doctor --fix"), "{fix_human}");
        assert!(
            !fix_flat.contains("run overgit doctor --fix"),
            "{fix_human}"
        );
        assert!(sandbox.root.join(".overgit/.git").is_dir());
        assert!(!sandbox.root.join(".overgit/gitdir").exists());
        assert!(!sandbox.root.join(".overgit/local/mutation.json").exists());
    }

    #[test]
    fn repeated_base_pull_owned_warnings_are_grouped_and_truncated() {
        let sandbox = Sandbox::new(&[("keep.txt", b"base\n")]).initialized();
        let paths = ["f1", "f2", "f3", "f4", "f5", "f6", "f7"];
        setup_upstream_changes(&sandbox, &paths);

        let human = sandbox.cli("doctor", 4).stdout_text().into_owned();
        assert!(
            human.contains("warning: base-pull-owned (7 paths)"),
            "{human}"
        );
        assert_eq!(
            human.matches("warning: base-pull-owned").count(),
            1,
            "{human}"
        );
        assert!(
            human.contains("paths: \"f1\", \"f2\", \"f3\", \"f4\", \"f5\" (+2 more)"),
            "{human}"
        );
        let expected_hint = "run overgit base pull, then overgit sync";
        assert_eq!(human.matches(expected_hint).count(), 1, "{human}");

        let porcelain = sandbox.cli("doctor --porcelain", 4).json();
        let pull_owned: Vec<_> = porcelain
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "base-pull-owned")
            .collect();
        assert_eq!(pull_owned.len(), 7);
        for finding in pull_owned {
            assert_eq!(finding["hint"], expected_hint);
        }
        assert_no_misleading_fix_hint(&porcelain);
    }

    #[test]
    fn info_entries_are_summarized_separately_from_warnings() {
        let sandbox = Sandbox::new(&[
            ("base.txt", b"base\n"),
            ("dir_a/a.txt", b"a\n"),
            ("dir_b/b.txt", b"b\n"),
            ("old.bak", b"bak\n"),
        ])
        .initialized();
        sandbox.run("rm dir_a dir_b");
        sandbox.run("rm --pattern *.bak");
        sandbox.run("commit -m rules");

        let human = sandbox.run("doctor").stdout_text().into_owned();
        let human_flat = human.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(human.contains("healthy"), "{human}");
        assert!(!human.contains("warning:"), "{human}");
        assert!(
            human_flat.contains(
                "info: 2 opaque directories, 1 delete pattern active; run overgit list or overgit doctor --verbose to view"
            ),
            "{human}"
        );
        assert!(!human.contains("opaque-directory"), "{human}");
        assert!(!human.contains("delete-pattern"), "{human}");

        let porcelain = sandbox.run("doctor --porcelain").json();
        let opaque_count = porcelain
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "opaque-directory" && f["severity"] == "info")
            .count();
        let pattern_count = porcelain
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "delete-pattern" && f["severity"] == "info")
            .count();
        assert_eq!(opaque_count, 2);
        assert_eq!(pattern_count, 1);
        assert_no_misleading_fix_hint(&porcelain);

        // Combine with a real warning and a non-routine info (base-detached).
        sandbox.git("checkout --detach HEAD");
        sandbox.git("update-index --skip-worktree -- base.txt");
        let combined = sandbox.cli("doctor", 4).stdout_text().into_owned();
        let combined_flat = combined.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(!combined.contains("healthy"), "{combined}");
        let warn_pos = combined.find("warning: unowned-skip").unwrap();
        let detached_pos = combined.find("info: base-detached").unwrap();
        let summary_pos = combined_flat
            .find("info: 2 opaque directories, 1 delete pattern active; run overgit list or overgit doctor --verbose to view")
            .unwrap();
        assert!(warn_pos < detached_pos, "{combined}");
        assert!(
            combined_flat.find("info: base-detached").unwrap() < summary_pos,
            "{combined}"
        );
        assert!(combined.contains("\n\ninfo: "), "{combined}");
    }

    #[test]
    fn smart_doctor_fix_reports_outcomes_and_skips_mutation_on_noops() {
        // 1. Healthy repo: nothing to fix, skips mutation::run even with index.lock present.
        let healthy = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        healthy.write(".overgit/gitdir/index.lock", b"stale lock\n");
        let out = healthy.run("doctor --fix").stdout_text().into_owned();
        assert!(out.contains("fix: nothing to fix\nhealthy\n"), "{out}");
        assert!(!healthy.root.join(".overgit/local/mutation.json").exists());
        fs::remove_file(healthy.root.join(".overgit/gitdir/index.lock")).unwrap();

        // 2. Info-only repo: nothing to fix, still prints healthy and info summary.
        let info_only = Sandbox::new(&[("dir/a.txt", b"a\n")]).initialized();
        info_only.run("rm dir");
        info_only.run("commit -m opaque");
        let out = info_only.run("doctor --fix").stdout_text().into_owned();
        assert!(out.contains("fix: nothing to fix\nhealthy\n"), "{out}");
        assert!(
            out.contains(
                "info: 1 opaque directory active; run overgit list or overgit doctor --verbose to view"
            ),
            "{out}"
        );

        // 3. Non-fixable warning only: nothing to fix automatically, skips mutation::run.
        let unfixable = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        unfixable.git("update-index --skip-worktree -- base.txt");
        unfixable.write(".overgit/gitdir/index.lock", b"stale lock\n");
        let out = unfixable.cli("doctor --fix", 4).stdout_text().into_owned();
        assert!(
            out.contains("fix: nothing to fix automatically\n\nwarning: unowned-skip"),
            "{out}"
        );
        assert!(!unfixable.root.join(".overgit/local/mutation.json").exists());

        // 4. Orphan overlay file: skipped without --rebuild, repaired with --rebuild.
        let orphan = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        orphan.write("orphan", b"payload\n");
        orphan.overlay("add --force orphan");
        let without_rebuild = orphan.cli("doctor --fix", 4).stdout_text().into_owned();
        assert!(
            without_rebuild.contains("fix: nothing to fix automatically"),
            "{without_rebuild}"
        );
        assert!(
            without_rebuild.contains("skipped: orphan-overlay-file \"orphan\": requires --rebuild"),
            "{without_rebuild}"
        );
        let with_rebuild = orphan
            .run("doctor --fix --rebuild")
            .stdout_text()
            .into_owned();
        assert!(
            with_rebuild.contains("fixed: repaired orphan-overlay-file \"orphan\""),
            "{with_rebuild}"
        );
        assert!(with_rebuild.contains("healthy"), "{with_rebuild}");

        // 5. Fixable + non-fixable warnings together.
        let mixed =
            Sandbox::new(&[("base.txt", b"base\n"), ("other.txt", b"other\n")]).initialized();
        mixed.commit_file("owned.txt", b"saved\n", "own");
        fs::remove_file(mixed.root.join("owned.txt")).unwrap();
        mixed.git("update-index --skip-worktree -- other.txt");
        let out = mixed.cli("doctor --fix", 4).stdout_text().into_owned();
        assert!(
            out.contains("fixed: repaired worktree-drift \"owned.txt\""),
            "{out}"
        );
        assert!(!out.contains("nothing to fix"), "{out}");
        assert!(
            out.contains("\n\nwarning: unowned-skip \"other.txt\""),
            "{out}"
        );
    }

    #[test]
    fn assume_unchanged_hints_reflect_fixability_and_manifest_invalid_skip_reason() {
        let sandbox = Sandbox::new(&[
            ("unowned.txt", b"base\n"),
            ("masked/staged.txt", b"base\n"),
            ("clean.txt", b"base\n"),
        ])
        .initialized();
        sandbox.run("rm masked");
        sandbox.commit_file("clean.txt", b"owned clean\n", "clean");

        // Stage a base change on a masked file so its assume-unchanged flag is not auto-fixable.
        sandbox.git("update-index --no-skip-worktree -- masked/staged.txt");
        sandbox.write("masked/staged.txt", b"base edit\n");
        sandbox.git("add masked/staged.txt");
        sandbox.git("update-index --assume-unchanged -- unowned.txt masked/staged.txt clean.txt");

        let porcelain = sandbox.cli("doctor --porcelain", 4).json();
        let unowned = row(
            &porcelain,
            &serde_json::json!({"code": "assume-unchanged", "path": "unowned.txt"}),
        )
        .unwrap();
        assert_eq!(unowned["fixable"], false);
        assert_eq!(
            unowned["hint"],
            "left under your control; clear it with git update-index --no-assume-unchanged <path> if unwanted"
        );

        let staged = row(
            &porcelain,
            &serde_json::json!({"code": "assume-unchanged", "path": "masked/staged.txt"}),
        )
        .unwrap();
        assert_eq!(staged["fixable"], false);
        assert_eq!(staged["hint"], "fix the staged change or path error first");

        let clean = row(
            &porcelain,
            &serde_json::json!({"code": "assume-unchanged", "path": "clean.txt"}),
        )
        .unwrap();
        assert_eq!(clean["fixable"], true);
        assert_eq!(clean["hint"], "run overgit doctor --fix to clear this flag");
        assert_no_misleading_fix_hint(&porcelain);

        // Corrupt manifest with no valid index or HEAD copy reports rebuild skip reason.
        let broken_manifest = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        broken_manifest.write(".overgit/manifest.json", b"corrupt\n");
        broken_manifest.overlay("rm --cached .overgit/manifest.json");
        broken_manifest.overlay("commit -m 'drop manifest'");
        let out = broken_manifest
            .cli("doctor --fix", 4)
            .stdout_text()
            .into_owned();
        let out_flat = out.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(out.contains("fix: nothing to fix automatically"), "{out}");
        assert!(
            out_flat.contains(
                "skipped: manifest-invalid \".overgit/manifest.json\": no valid index or HEAD copy survives; requires --rebuild"
            ),
            "{out}"
        );
    }

    #[test]
    fn quiet_flag_suppresses_human_output_while_preserving_exit_codes() {
        let healthy = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        let out = healthy.run("-q doctor");
        assert!(out.stdout.is_empty(), "{}", out.stdout_text());
        let out = healthy.run("-q doctor --fix");
        assert!(out.stdout.is_empty(), "{}", out.stdout_text());

        let warned = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        warned.git("update-index --skip-worktree -- base.txt");
        let out = warned.cli("-q doctor", 4);
        assert!(out.stdout.is_empty(), "{}", out.stdout_text());
        let out = warned.cli("-q doctor --fix", 4);
        assert!(out.stdout.is_empty(), "{}", out.stdout_text());

        let fixable = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        fixable.commit_file("owned.txt", b"saved\n", "own");
        fs::remove_file(fixable.root.join("owned.txt")).unwrap();
        let out = fixable.run("-q doctor --fix");
        assert!(out.stdout.is_empty(), "{}", out.stdout_text());
        fixable.assert_file("owned.txt", b"saved\n");
    }

    #[test]
    fn blocked_doctor_fix_reports_blockers_without_false_rebuild_guidance() {
        // Case 1: base-operation-in-progress with a recoverable manifest-invalid.
        let busy = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        busy.commit_file("owned.txt", b"saved\n", "own");
        let head = busy.git("rev-parse HEAD");
        busy.write(".git/MERGE_HEAD", &head);
        busy.write(".overgit/manifest.json", b"corrupt working copy\n");

        let out = busy.cli("doctor --fix", 4).stdout_text().into_owned();
        assert!(out.contains("fix: nothing to fix automatically"), "{out}");
        assert!(
            out.contains("skipped: automatic repairs: blocked by base-operation-in-progress"),
            "{out}"
        );
        assert!(
            !out.contains("no valid index or HEAD copy survives; requires --rebuild"),
            "{out}"
        );
        busy.assert_file(".overgit/manifest.json", b"corrupt working copy\n");

        // Case 2: corrupt pull state (pull-state-invalid) must exit 4, not crash with exit 1.
        let corrupt_pull = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        corrupt_pull.commit_file("owned.txt", b"saved\n", "own");
        corrupt_pull.write(".overgit/local/pull/state.json", b"{broken\n");
        corrupt_pull.write(".overgit/manifest.json", b"corrupt working copy\n");

        let out = corrupt_pull
            .cli("doctor --fix", 4)
            .stdout_text()
            .into_owned();
        assert!(out.contains("fix: nothing to fix automatically"), "{out}");
        assert!(
            out.contains("skipped: automatic repairs: blocked by pull-state-invalid"),
            "{out}"
        );
        assert!(
            !out.contains("no valid index or HEAD copy survives; requires --rebuild"),
            "{out}"
        );
        corrupt_pull.assert_file(".overgit/manifest.json", b"corrupt working copy\n");
    }

    #[test]
    fn doctor_fix_repairs_corrupt_staged_manifest_when_working_manifest_is_valid() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        sandbox.commit_file("owned.txt", b"saved\n", "own");
        let valid_manifest = sandbox.read(".overgit/manifest.json");
        let corrupt_staged = b"corrupt staged manifest\n";
        sandbox.write(".overgit/manifest.json", corrupt_staged);
        sandbox.overlay("add --force .overgit/manifest.json");
        sandbox.write(".overgit/manifest.json", &valid_manifest);

        let before = sandbox.run("doctor --porcelain").json();
        assert!(before.as_array().unwrap().is_empty(), "{before}");

        let out = sandbox.run("doctor --fix").stdout_text().into_owned();
        assert!(
            out.contains("fixed: repaired invalid indexed manifest \".overgit/manifest.json\""),
            "{out}"
        );
        assert!(out.contains("healthy"), "{out}");
        assert_eq!(
            sandbox.overlay("show :.overgit/manifest.json"),
            valid_manifest
        );
        sandbox.assert_backups(&[corrupt_staged]);
    }

    #[test]
    fn doctor_verbose_expands_truncated_paths_and_routine_infos() {
        let sandbox = Sandbox::new(&[
            ("dir_a/a.txt", b"a\n"),
            ("dir_b/b.txt", b"b\n"),
            ("old.bak", b"bak\n"),
        ])
        .initialized();
        let paths = ["f1", "f2", "f3", "f4", "f5", "f6", "f7"];
        setup_upstream_changes(&sandbox, &paths);
        sandbox.run("rm dir_a dir_b");
        sandbox.run("rm --pattern *.bak");
        sandbox.run("commit -m rules");

        let compact = sandbox.cli("doctor", 4).stdout_text().into_owned();
        assert!(compact.contains("(+2 more)"), "{compact}");
        assert!(!compact.contains("opaque-directory"), "{compact}");
        assert!(!compact.contains("delete-pattern"), "{compact}");

        for flag in ["--verbose", "-v"] {
            let verbose = sandbox.cli(&["doctor", flag], 4).stdout_text().into_owned();
            assert!(!verbose.contains("(+2 more)"), "{flag}: {verbose}");
            for path in paths {
                assert!(
                    verbose.contains(&format!("\"{path}\"")),
                    "{flag}: {verbose}"
                );
            }
            assert!(
                verbose.contains("info: opaque-directory \"dir_a\""),
                "{flag}: {verbose}"
            );
            assert!(
                verbose.contains("info: opaque-directory \"dir_b\""),
                "{flag}: {verbose}"
            );
            assert!(
                verbose.contains("info: delete-pattern \"*.bak\""),
                "{flag}: {verbose}"
            );
            assert!(!verbose.contains('`'), "{flag}: {verbose}");
        }
    }

    #[test]
    fn doctor_color_and_narrow_columns_wrapping_behave_cleanly() {
        let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
        make_legacy_pair_with_locked_broken_worktree(&sandbox);
        sandbox.git("update-index --skip-worktree -- base.txt");

        let plain = sandbox
            .command(crate::support::OVERGIT)
            .env("COLUMNS", "72")
            .env("NO_COLOR", "1")
            .args(["doctor"])
            .output()
            .unwrap();
        assert_eq!(plain.status.code(), Some(4));
        let plain_text = plain.stdout_text().into_owned();
        assert!(!plain_text.contains('\x1b'), "{plain_text:?}");
        assert!(!plain_text.contains('`'), "{plain_text}");
        assert!(
            plain_text.contains("\n\nwarning: unowned-skip"),
            "{plain_text}"
        );
        for line in plain_text.lines() {
            if !line.is_empty()
                && !line.starts_with("warning:")
                && !line.starts_with("info:")
                && !line.starts_with("  hint:")
                && !line.starts_with("  paths:")
            {
                assert!(
                    line.starts_with("      "),
                    "continuation line must stay indented: {line:?}\n{plain_text}"
                );
            }
        }

        let colored = sandbox
            .command(crate::support::OVERGIT)
            .env("COLUMNS", "72")
            .args(["--color=always", "doctor"])
            .output()
            .unwrap();
        assert_eq!(colored.status.code(), Some(4));
        let color_text = colored.stdout_text().into_owned();
        assert!(
            color_text.contains("\x1b[1;33mwarning:\x1b[0m"),
            "{color_text:?}"
        );
        assert!(
            color_text.contains("\x1b[36mhint:\x1b[0m"),
            "{color_text:?}"
        );
        assert!(
            color_text.contains("\x1b[1movergit worktree prune\x1b[0m"),
            "{color_text:?}"
        );

        let never = sandbox
            .command(crate::support::OVERGIT)
            .env("COLUMNS", "72")
            .args(["--color=never", "doctor"])
            .output()
            .unwrap();
        assert_eq!(never.status.code(), Some(4));
        assert!(!never.stdout_text().contains('\x1b'));
    }

    #[test]
    fn sync_pending_messages_name_exact_resolve_commands_by_situation() {
        let sandbox = Sandbox::new(&[
            ("conflict.txt", b"base\n"),
            ("binary.bin", b"a\0b\n"),
            ("deleted.txt", b"base\n"),
            ("whiteout.txt", b"base v1\n"),
        ])
        .initialized();
        sandbox.commit_file("conflict.txt", b"ours\n", "conflict");
        sandbox.commit_file("binary.bin", b"c\0d\n", "binary");
        sandbox.commit_file("deleted.txt", b"ours\n", "deleted");
        sandbox.write("collision.txt", b"ours collision\n");
        sandbox.run("add collision.txt");
        sandbox.run("rm whiteout.txt");
        sandbox.run("commit -m setup");

        sandbox.upstream(&[
            ("conflict.txt", Some(b"theirs\n")),
            ("binary.bin", Some(b"e\0f\n")),
            ("deleted.txt", None),
            ("collision.txt", Some(b"theirs collision\n")),
            ("whiteout.txt", Some(b"base v2\n")),
        ]);

        let out = sandbox.cli("sync", 3);
        let stderr = out.stderr_text();
        let flat = stderr.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(!stderr.contains('`'), "{stderr}");
        assert!(
            flat.contains("edit markers, then run overgit resolve \"conflict.txt\""),
            "{stderr}"
        );
        assert!(
            flat.contains("run overgit resolve --keep \"binary.bin\" or overgit resolve --take-upstream \"binary.bin\""),
            "{stderr}"
        );
        assert!(
            flat.contains("run overgit resolve --keep \"deleted.txt\" or overgit resolve --take-upstream \"deleted.txt\""),
            "{stderr}"
        );
        assert!(
            flat.contains("run overgit resolve --adopt \"collision.txt\" or overgit resolve --take-upstream \"collision.txt\""),
            "{stderr}"
        );
        assert!(flat.contains("overgit sync --continue"), "{stderr}");
        // Verify whiteout resolve --keep works outside the active sync (since upstream content updates auto-sync whiteouts).
        sandbox.run("sync --abort");
        let whiteout_resolve = sandbox.run("resolve --keep whiteout.txt");
        assert_eq!(whiteout_resolve.status.code(), Some(0));
    }
}
