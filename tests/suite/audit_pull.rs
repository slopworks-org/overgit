#[cfg(test)]
mod tests {
    use crate::support::{OutputExt as _, Pair, assert_file, cli_code as cli, git_ok as git};
    use std::fs;

    impl Pair {
        fn diverge(&self) {
            Self::commit(&self.source, b"upstream overlay\n", "upstream");
            Self::commit(&self.destination, b"local overlay\n", "local");
        }
        fn index(&self) -> Vec<u8> {
            fs::read(self.destination.join(".overgit/gitdir/index")).unwrap()
        }
        fn loose_head(&self) -> Option<Vec<u8>> {
            let gitdir = self.destination.join(".overgit/gitdir");
            let head = fs::read_to_string(gitdir.join("HEAD")).ok()?;
            let reference = head.trim().strip_prefix("ref: ")?;
            fs::read(gitdir.join(reference)).ok()
        }
        fn head(&self) -> Vec<u8> {
            self.loose_head()
                .unwrap_or_else(|| cli(&self.destination, "git rev-parse HEAD", 0).stdout)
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
    fn conflicted_pull_writes_markers_in_working_tree_keeps_base_clean_and_continues() {
        let pair = Pair::new();
        pair.diverge();
        let head = pair.head();
        let index = pair.index();
        let out = cli(&pair.destination, "pull --no-rebase", 3);
        assert!(
            out.stdout_text().contains("conflict:"),
            "{}",
            out.stdout_text()
        );
        assert_eq!(pair.head(), head);
        assert_eq!(pair.index(), index);
        assert!(!pair.destination.join(".overgit/local/pull/tree").exists());
        assert!(pair.destination.join(".overgit/local/pull.json").exists());
        assert!(
            String::from_utf8_lossy(&fs::read(pair.destination.join("f")).unwrap())
                .contains("<<<<<<<")
        );
        // Base git status stays completely clean during conflict resolution.
        assert!(git(&pair.destination, &["status", "--porcelain"]).is_empty());

        // --continue rejects remaining conflict markers with exit 3.
        let still = cli(&pair.destination, "pull --continue", 3);
        assert!(
            still.stdout_text().contains("conflict markers remain"),
            "{}",
            still.stdout_text()
        );

        // Editing the conflicted file directly in the working tree and continuing finishes the pull.
        fs::write(pair.destination.join("f"), b"resolved both versions\n").unwrap();
        cli(&pair.destination, "pull --continue", 0);
        assert_file(&pair.destination, "f", b"resolved both versions\n");
        assert!(!pair.destination.join(".overgit/local/pull.json").exists());
        assert!(git(&pair.destination, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn pull_abort_restores_pre_pull_state() {
        let pair = Pair::new();
        pair.diverge();
        let head = pair.head();
        let index = pair.index();
        cli(&pair.destination, "pull --no-rebase", 3);
        fs::write(pair.destination.join("f"), b"half resolved\n").unwrap();
        let out = cli(&pair.destination, "pull --abort", 0);
        assert!(out.stdout_text().contains("aborted pull"));
        assert_eq!(pair.head(), head);
        assert_eq!(pair.index(), index);
        assert_file(&pair.destination, "f", b"local overlay\n");
        assert!(!pair.destination.join(".overgit/local/pull.json").exists());
        assert!(git(&pair.destination, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn conflicted_rebase_resolves_directly_in_working_tree_and_keeps_base_clean() {
        let pair = Pair::new();
        pair.diverge();
        let head = pair.head();
        cli(&pair.destination, "pull --rebase", 3);
        assert_eq!(pair.head(), head);
        assert!(
            String::from_utf8_lossy(&fs::read(pair.destination.join("f")).unwrap())
                .contains("<<<<<<<")
        );
        assert!(git(&pair.destination, &["status", "--porcelain"]).is_empty());
        fs::write(pair.destination.join("f"), b"rebased resolution\n").unwrap();
        cli(&pair.destination, "pull --continue", 0);
        assert_file(&pair.destination, "f", b"rebased resolution\n");
        assert!(git(&pair.destination, &["status", "--porcelain"]).is_empty());
        assert!(!pair.destination.join(".overgit/local/pull.json").exists());
    }

    #[test]
    fn disjoint_overlay_additions_merge_manifest_cleanly_without_conflict() {
        let pair = Pair::new();
        fs::write(pair.source.join("from_a.txt"), b"from a\n").unwrap();
        cli(&pair.source, "add from_a.txt", 0);
        cli(&pair.source, "commit -m 'add a'", 0);

        fs::write(pair.destination.join("from_b.txt"), b"from b\n").unwrap();
        cli(&pair.destination, "add from_b.txt", 0);
        cli(&pair.destination, "commit -m 'add b'", 0);

        cli(&pair.destination, "pull --no-rebase", 0);
        assert_file(&pair.destination, "from_a.txt", b"from a\n");
        assert_file(&pair.destination, "from_b.txt", b"from b\n");
        assert!(git(&pair.destination, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn pull_rejects_unknown_fetch_flags_and_branch_drift() {
        let pair = Pair::new();
        pair.diverge();
        let head = pair.head();
        let index = pair.index();
        let staged = cli(&pair.destination, "git ls-files --stage -z", 0).stdout;
        for invalid in ["pull --status", "pull --git status"] {
            let rejected = cli(&pair.destination, invalid, 1);
            assert!(
                rejected.stderr_text().contains("unknown option"),
                "{invalid}: {}",
                rejected.stderr_text()
            );
            assert_eq!(pair.head(), head);
            assert_eq!(pair.index(), index);
            assert_file(&pair.destination, "f", b"local overlay\n");
            assert!(!pair.destination.join(".overgit/local/pull.json").exists());
        }
        cli(&pair.destination, "pull --ff-only", 1);

        cli(&pair.destination, "pull --no-rebase", 3);
        fs::write(pair.destination.join("f"), b"resolved\n").unwrap();
        cli(&pair.destination, "git checkout -b other", 0);
        cli(&pair.destination, "pull --continue", 1);
        cli(&pair.destination, "git checkout main", 0);
        assert_eq!(pair.head(), head);
        assert_eq!(
            cli(&pair.destination, "git ls-files --stage -z", 0).stdout,
            staged
        );
        cli(&pair.destination, "pull --abort", 0);
    }

    #[test]
    fn clean_pull_rebase_succeeds_without_force_when_upstream_modifies_and_removes_files() {
        let sandbox = crate::support::Sandbox::new(&[
            ("a", b"base a\n"),
            ("b", b"base b\n"),
            ("c", b"base c\n"),
            ("other", b"base other\n"),
        ])
        .initialized();
        sandbox.own_file("a", b"common a\n");
        sandbox.own_file("b", b"common b\n");
        sandbox.own_file("c", b"common c\n");
        sandbox.own_file("d", b"common addition\n");
        sandbox.run("commit -m common");

        let dest = sandbox.clone_overlay(&sandbox.root.join(".overgit/gitdir"));

        // Source modifies `a`, whiteouts `b`, untracks `c`, and removes addition `d`.
        fs::write(sandbox.root.join("a"), b"upstream a\n").unwrap();
        cli(&sandbox.root, "rm b", 0);
        cli(&sandbox.root, "untrack c", 0);
        cli(&sandbox.root, "rm d", 0);
        cli(
            &sandbox.root,
            "commit -m 'upstream updates and removals'",
            0,
        );

        // Destination commits to a separate file so HEAD is not an ancestor of rebased target.
        fs::write(dest.join("local_only"), b"local addition\n").unwrap();
        cli(&dest, "add local_only", 0);
        cli(&dest, "commit -m 'local commit'", 0);

        // Clean `pull --rebase` without `--force` must succeed with exit 0.
        cli(&dest, "pull --rebase", 0);
        assert_file(&dest, "a", b"upstream a\n");
        assert!(!dest.join("b").exists());
        assert_file(&dest, "c", b"base c\n");
        assert!(!dest.join("d").exists());
        assert_file(&dest, "local_only", b"local addition\n");
        assert_eq!(git(&dest, "ls-files -v -- c"), b"H c\n");
        assert!(git(&dest, "status --porcelain -uall").is_empty());
        cli(&dest, "doctor", 0);
    }

    #[test]
    fn pending_pull_blocks_mutating_commands_while_status_and_doctor_succeed() {
        let pair = Pair::new();
        // Configure a base upstream remote on destination so `overgit base pull` can be tested too.
        git(
            &pair.destination,
            &["branch", "--set-upstream-to=origin/main"],
        );
        // Trigger a conflict that marks BOTH `f` and `.overgit/manifest.json`.
        cli(&pair.source, "rm f", 0);
        cli(&pair.source, "commit -m 'rm f'", 0);
        Pair::commit(&pair.destination, b"local modified\n", "modify f");

        cli(&pair.destination, "pull --no-rebase", 3);
        let manifest_before = fs::read(pair.destination.join(".overgit/manifest.json")).unwrap();
        assert!(
            String::from_utf8_lossy(&manifest_before).contains("<<<<<<<"),
            "expected conflict markers in manifest.json"
        );
        let f_before = fs::read(pair.destination.join("f")).unwrap();
        assert!(
            pair.loose_head().is_some(),
            "expected loose HEAD ref for fast verification"
        );
        let head_before = pair.head();
        let index_before = pair.index();

        let source_overlay = pair.source.join(".overgit/gitdir");
        let clone_arg = source_overlay.to_str().unwrap();
        let blocked_commands: Vec<Vec<&str>> = vec![
            vec!["commit", "-m", "should fail"],
            vec!["add", "f"],
            vec!["rm", "f"],
            vec!["untrack", "f"],
            vec!["attach"],
            vec!["detach"],
            vec!["sync"],
            vec!["base", "pull"],
            vec!["clone", clone_arg],
        ];
        for args in blocked_commands {
            let out = cli(&pair.destination, &args, 1);
            assert!(
                out.stderr_text().contains("pull in progress"),
                "{args:?} stderr: {}",
                out.stderr_text()
            );
            assert_eq!(pair.head(), head_before, "{args:?} mutated HEAD");
            assert_eq!(pair.index(), index_before, "{args:?} mutated index");
            assert_eq!(
                fs::read(pair.destination.join("f")).unwrap(),
                f_before,
                "{args:?} mutated f"
            );
            assert_eq!(
                fs::read(pair.destination.join(".overgit/manifest.json")).unwrap(),
                manifest_before,
                "{args:?} mutated manifest.json"
            );
        }

        // Read-only `status` and `doctor` must succeed cleanly even while manifest.json has markers.
        let status_human = cli(&pair.destination, "status", 0);
        assert!(
            status_human.stdout_text().contains("pull in progress"),
            "{}",
            status_human.stdout_text()
        );
        let status_json = cli(&pair.destination, "status --porcelain", 0).json();
        assert!(status_json["pull"].is_object());

        let doctor_out = crate::support::cli(&pair.destination, "doctor --porcelain");
        assert!(
            matches!(doctor_out.status.code(), Some(0 | 4)),
            "doctor crashed: {}",
            doctor_out.stderr_text()
        );
        let problems = doctor_out.json();
        assert!(
            crate::support::row(&problems, &serde_json::json!({"code": "pull-in-progress"}))
                .is_some(),
            "{problems}"
        );
        assert!(
            crate::support::row(&problems, &serde_json::json!({"code": "manifest-invalid"}))
                .is_none(),
            "should not emit manifest-invalid during pending pull: {problems}"
        );

        cli(&pair.destination, "pull --abort", 0);
        assert_file(&pair.destination, "f", b"local modified\n");
        assert!(git(&pair.destination, "status --porcelain -uall").is_empty());
    }

    fn assert_multistep_pull_rebase_cleans_step1(conflict_step2: bool, abort_at_end: bool) {
        let sandbox = crate::support::Sandbox::new(&[
            ("f", b"base f\n"),
            ("g", b"base g\n"),
            ("ovr", b"base ovr\n"),
        ])
        .initialized();
        sandbox.own_file("f", b"common f\n");
        sandbox.own_file("g", b"common g\n");
        sandbox.run("commit -m common");

        let dest = sandbox.clone_overlay(&sandbox.root.join(".overgit/gitdir"));

        // Source edits `f` and `g`.
        fs::write(sandbox.root.join("f"), b"upstream f\n").unwrap();
        fs::write(sandbox.root.join("g"), b"upstream g\n").unwrap();
        cli(&sandbox.root, "commit -m upstream", 0);

        // Destination C1: conflicts on `f`, adds `step1_add`, overrides `ovr`.
        fs::write(dest.join("f"), b"local f c1\n").unwrap();
        fs::write(dest.join("step1_add"), b"temp addition\n").unwrap();
        fs::write(dest.join("ovr"), b"temp override\n").unwrap();
        cli(&dest, "add f step1_add ovr", 0);
        cli(&dest, "commit -m c1", 0);

        // Destination C2: removes `step1_add`, untracks `ovr`, optionally conflicts on `g`.
        cli(&dest, "rm step1_add", 0);
        cli(&dest, "untrack ovr", 0);
        if conflict_step2 {
            fs::write(dest.join("g"), b"local g c2\n").unwrap();
        }
        cli(&dest, "commit -m c2", 0);
        let head_before = cli(&dest, "git rev-parse HEAD", 0).stdout;

        // Start pull --rebase: step 1 conflicts on `f` and materializes `step1_add` + `ovr`.
        cli(&dest, "pull --rebase", 3);
        assert!(dest.join("step1_add").exists());
        assert_file(&dest, "ovr", b"temp override\n");
        assert!(git(&dest, "status --porcelain -uall").is_empty());

        // Resolve step 1 conflict on `f`.
        fs::write(dest.join("f"), b"resolved f\n").unwrap();

        if conflict_step2 {
            cli(&dest, "pull --continue", 3);
            // Step 2 removed `step1_add` and untracked `ovr` cleanly even mid-rebase.
            assert!(!dest.join("step1_add").exists());
            assert_file(&dest, "ovr", b"base ovr\n");
            assert_eq!(git(&dest, "ls-files -v -- ovr"), b"H ovr\n");
            assert!(git(&dest, "status --porcelain -uall").is_empty());

            if abort_at_end {
                cli(&dest, "pull --abort", 0);
                assert_eq!(cli(&dest, "git rev-parse HEAD", 0).stdout, head_before);
                assert_file(&dest, "f", b"local f c1\n");
                assert_file(&dest, "g", b"local g c2\n");
            } else {
                fs::write(dest.join("g"), b"resolved g\n").unwrap();
                cli(&dest, "pull --continue", 0);
                assert_file(&dest, "f", b"resolved f\n");
                assert_file(&dest, "g", b"resolved g\n");
            }
        } else if abort_at_end {
            cli(&dest, "pull --abort", 0);
            assert_eq!(cli(&dest, "git rev-parse HEAD", 0).stdout, head_before);
            assert_file(&dest, "f", b"local f c1\n");
        } else {
            cli(&dest, "pull --continue", 0);
            assert_file(&dest, "f", b"resolved f\n");
            assert_file(&dest, "g", b"upstream g\n");
        }

        assert!(!dest.join("step1_add").exists());
        assert_file(&dest, "ovr", b"base ovr\n");
        assert_eq!(git(&dest, "ls-files -v -- ovr"), b"H ovr\n");
        assert!(
            git(&dest, "status --porcelain -uall").is_empty(),
            "dirty base (conflict_step2={conflict_step2}, abort={abort_at_end}): {}",
            String::from_utf8_lossy(&git(&dest, "status --porcelain -uall"))
        );
        cli(&dest, "doctor", 0);
    }

    #[test]
    fn multistep_pull_rebase_no_step2_conflict_continues() {
        assert_multistep_pull_rebase_cleans_step1(false, false);
    }

    #[test]
    fn multistep_pull_rebase_no_step2_conflict_aborts() {
        assert_multistep_pull_rebase_cleans_step1(false, true);
    }

    #[test]
    fn multistep_pull_rebase_step2_conflict_continues() {
        assert_multistep_pull_rebase_cleans_step1(true, false);
    }

    #[test]
    fn multistep_pull_rebase_step2_conflict_aborts() {
        assert_multistep_pull_rebase_cleans_step1(true, true);
    }

    #[test]
    fn forced_conflict_pull_abort_cleans_materialized_directory_obstruction() {
        let pair = Pair::new();
        pair.diverge();
        // Source adds a new file `obstruction` alongside the conflicting change.
        fs::write(pair.source.join("obstruction"), b"incoming file\n").unwrap();
        cli(&pair.source, "add obstruction", 0);
        cli(&pair.source, "commit -m 'add obstruction file'", 0);

        // Destination has a directory at `obstruction`.
        fs::create_dir(pair.destination.join("obstruction")).unwrap();
        fs::write(pair.destination.join("obstruction/keep"), b"dir content\n").unwrap();

        // Without --force, pull refuses the directory obstruction.
        let refused = cli(&pair.destination, "pull --no-rebase", 1);
        assert!(
            refused.stderr_text().contains("directory obstruction"),
            "{}",
            refused.stderr_text()
        );

        // With --force, pull overwrites the directory and writes conflict markers on `f`.
        cli(&pair.destination, "pull --no-rebase --force", 3);
        assert_file(&pair.destination, "obstruction", b"incoming file\n");

        // Aborting removes the materialized file instead of leaving it orphaned.
        cli(&pair.destination, "pull --abort", 0);
        assert!(!pair.destination.join("obstruction").exists());
        assert!(git(&pair.destination, "status --porcelain -uall").is_empty());
        cli(&pair.destination, "doctor", 0);
    }

    #[test]
    fn rebase_step2_refuses_dirty_working_file_without_force() {
        let sandbox = crate::support::Sandbox::new(&[
            ("f", b"base f\n"),
            ("g", b"base g\n"),
            ("h", b"base h\n"),
        ])
        .initialized();
        sandbox.own_file("f", b"common f\n");
        sandbox.own_file("g", b"common g\n");
        sandbox.run("commit -m common");

        let dest = sandbox.clone_overlay(&sandbox.root.join(".overgit/gitdir"));
        fs::write(sandbox.root.join("f"), b"upstream f\n").unwrap();
        fs::write(sandbox.root.join("g"), b"upstream g\n").unwrap();
        cli(&sandbox.root, "commit -m upstream", 0);

        fs::write(dest.join("f"), b"local f\n").unwrap();
        cli(&dest, "commit -m c1", 0);
        fs::write(dest.join("g"), b"local g\n").unwrap();
        fs::write(dest.join("h"), b"local h\n").unwrap();
        cli(&dest, "add h", 0);
        cli(&dest, "commit -m c2", 0);
        // Untrack `h` in C3 so pre-pull does not own `h` (step 2 introduces it, step 3 removes it).
        cli(&dest, "untrack h", 0);
        cli(&dest, "commit -m c3", 0);

        // Dirty `h` in base working tree BEFORE starting pull --rebase (not touched by step 1).
        fs::write(dest.join("h"), b"uncommitted base edit\n").unwrap();
        cli(&dest, "pull --rebase", 3);
        fs::write(dest.join("f"), b"resolved f\n").unwrap();

        // Step 2 touches `h` and must refuse to clobber the dirty working file without --force!
        let refused = cli(&dest, "pull --continue", 1);
        assert!(
            refused.stderr_text().contains("uncommitted changes"),
            "{}",
            refused.stderr_text()
        );
        assert_file(&dest, "h", b"uncommitted base edit\n");

        cli(&dest, "pull --abort", 0);
        assert_file(&dest, "h", b"uncommitted base edit\n");
    }

    #[test]
    fn manifest_structural_conflict_writes_markers_blocks_continue_and_supports_abort() {
        let pair = Pair::new();
        // Source whiteouts `f`; destination switches `f` to `replace` (same content).
        cli(&pair.source, "rm f", 0);
        cli(&pair.source, "commit -m 'rm f'", 0);

        cli(&pair.destination, "add --replace f", 0);
        cli(&pair.destination, "commit -m 'replace f'", 0);
        let original_manifest = fs::read(pair.destination.join(".overgit/manifest.json")).unwrap();

        cli(&pair.destination, "pull --no-rebase", 3);
        let conflicted_manifest =
            fs::read_to_string(pair.destination.join(".overgit/manifest.json")).unwrap();
        assert!(
            conflicted_manifest.contains("<<<<<<<")
                && conflicted_manifest.contains("=======")
                && conflicted_manifest.contains(">>>>>>>"),
            "missing conflict markers in manifest.json:\n{conflicted_manifest}"
        );

        // --continue must exit 3 (markers remain), never silently commit ours or crash on JSON.
        let still = cli(&pair.destination, "pull --continue", 3);
        assert!(
            still.stdout_text().contains("conflict markers remain"),
            "{}",
            still.stdout_text()
        );

        // --abort restores pre-pull state cleanly.
        cli(&pair.destination, "pull --abort", 0);
        assert_eq!(
            fs::read(pair.destination.join(".overgit/manifest.json")).unwrap(),
            original_manifest
        );
        assert_file(&pair.destination, "f", b"common overlay\n");
        assert!(git(&pair.destination, "status --porcelain -uall").is_empty());

        // Re-run, resolve manifest.json to keep `replace`, and continue cleanly.
        cli(&pair.destination, "pull --no-rebase", 3);
        fs::write(
            pair.destination.join(".overgit/manifest.json"),
            &original_manifest,
        )
        .unwrap();
        cli(&pair.destination, "pull --continue", 0);
        assert_file(&pair.destination, "f", b"common overlay\n");
        assert_eq!(
            crate::support::manifest(&pair.destination)["entries"]["f"]["kind"],
            "replace"
        );
        assert!(git(&pair.destination, "status --porcelain -uall").is_empty());
        cli(&pair.destination, "doctor", 0);
    }

    fn assert_modify_delete_conflict(removal_cmd: &str) {
        let pair = Pair::new();
        cli(&pair.source, removal_cmd, 0);
        cli(&pair.source, "commit -m 'remove f'", 0);

        // Destination edits `f` without changing manifest.json.
        Pair::commit(&pair.destination, b"important local v2\n", "edit f");
        let original_manifest = fs::read(pair.destination.join(".overgit/manifest.json")).unwrap();

        cli(&pair.destination, "pull --no-rebase", 3);
        let f_text = fs::read_to_string(pair.destination.join("f")).unwrap();
        let manifest_text =
            fs::read_to_string(pair.destination.join(".overgit/manifest.json")).unwrap();
        assert!(
            f_text.contains("<<<<<<<") && f_text.contains("important local v2"),
            "expected conflict markers in f ({removal_cmd}):\n{f_text}"
        );
        assert!(
            manifest_text.contains("<<<<<<<") && manifest_text.contains(">>>>>>>"),
            "expected conflict markers in manifest.json ({removal_cmd}):\n{manifest_text}"
        );

        // --continue must refuse with exit 3 until resolved.
        let still = cli(&pair.destination, "pull --continue", 3);
        assert!(
            still.stdout_text().contains("conflict markers remain"),
            "{}",
            still.stdout_text()
        );

        // --abort restores pre-pull content cleanly.
        cli(&pair.destination, "pull --abort", 0);
        assert_file(&pair.destination, "f", b"important local v2\n");
        assert_eq!(
            fs::read(pair.destination.join(".overgit/manifest.json")).unwrap(),
            original_manifest
        );
        assert!(git(&pair.destination, "status --porcelain -uall").is_empty());

        // Resolve explicitly to keep `f` with `kept v2\n` and finish.
        cli(&pair.destination, "pull --no-rebase", 3);
        fs::write(
            pair.destination.join(".overgit/manifest.json"),
            &original_manifest,
        )
        .unwrap();
        fs::write(pair.destination.join("f"), b"kept v2\n").unwrap();
        cli(&pair.destination, "pull --continue", 0);
        assert_file(&pair.destination, "f", b"kept v2\n");
        assert!(git(&pair.destination, "status --porcelain -uall").is_empty());
        cli(&pair.destination, "doctor", 0);
    }

    #[test]
    fn modify_delete_conflict_rm_writes_markers_and_never_silently_discards_edits() {
        assert_modify_delete_conflict("rm f");
    }

    #[test]
    fn modify_delete_conflict_untrack_writes_markers_and_never_silently_discards_edits() {
        assert_modify_delete_conflict("untrack f");
    }

    #[test]
    fn conflicted_pull_excludes_untracked_files_under_opaque_dir_and_delete_pattern() {
        let sandbox = crate::support::Sandbox::new(&[
            ("f", b"base f\n"),
            ("m", b"base m\n"),
            ("rules/base.txt", b"base rule\n"),
            ("docs/base.spec", b"base spec\n"),
        ])
        .initialized();
        sandbox.own_file("f", b"common f\n");
        sandbox.own_file("m", b"common m\n");
        sandbox.run("rm rules");
        sandbox.run("rm --pattern '*.spec'");
        sandbox.run("commit -m common");

        let dest = sandbox.clone_overlay(&sandbox.root.join(".overgit/gitdir"));

        // Source conflicts on `f` and `m` (forcing manifest conflict so result.manifest is ours),
        // AND adds untracked files inside opaque dir `rules/` and matching pattern `*.spec`.
        fs::write(sandbox.root.join("f"), b"upstream f\n").unwrap();
        cli(&sandbox.root, "rm m", 0);
        fs::create_dir_all(sandbox.root.join("rules")).unwrap();
        fs::write(
            sandbox.root.join("rules/upstream_only.txt"),
            b"opaque add\n",
        )
        .unwrap();
        fs::write(sandbox.root.join("upstream_only.spec"), b"pattern add\n").unwrap();
        cli(
            &sandbox.root,
            "add rules/upstream_only.txt upstream_only.spec",
            0,
        );
        cli(&sandbox.root, "commit -m upstream", 0);

        fs::write(dest.join("f"), b"local f\n").unwrap();
        cli(&dest, "add --replace m", 0);
        cli(&dest, "commit -m local", 0);

        cli(&dest, "pull --no-rebase", 3);
        assert_file(&dest, "rules/upstream_only.txt", b"opaque add\n");
        assert_file(&dest, "upstream_only.spec", b"pattern add\n");
        assert!(
            git(&dest, "status --porcelain -uall").is_empty(),
            "untracked masked files leaked into base git status:\n{}",
            String::from_utf8_lossy(&git(&dest, "status --porcelain -uall"))
        );

        cli(&dest, "pull --abort", 0);
        assert!(!dest.join("rules/upstream_only.txt").exists());
        assert!(!dest.join("upstream_only.spec").exists());
        assert!(git(&dest, "status --porcelain -uall").is_empty());
        cli(&dest, "doctor", 0);
    }
}
