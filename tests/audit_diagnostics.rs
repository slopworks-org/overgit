mod support;
#[cfg(test)]
mod tests {
    use crate::support::assert_file;
    use crate::support::row;
    use crate::support::{OutputExt as _, Sandbox};
    use base64::Engine as _;
    use serde_json::Value;
    use std::fs;
    impl Sandbox {
        fn own(&self) {
            self.commit_file("f", b"saved overlay\n", "overlay");
        }
        fn doctor(&self, expected: i32) -> Value {
            let report = self.cli("doctor --porcelain", expected).json();
            for problem in report.as_array().unwrap() {
                assert!(problem["code"].is_string());
                assert!(problem["path"].is_null() || problem["path"].is_string());
                assert!(problem["fixable"].is_boolean());
                assert!(problem["message"].is_string());
                assert!(problem["hint"].is_string());
            }
            report
        }
    }
    fn has_code(report: &Value, code: &str) -> bool {
        row(report, &serde_json::json!({"code": code})).is_some()
    }

    #[test]
    fn recovery_inventory_is_quiet_when_missing_or_empty() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        assert!(!has_code(&sandbox.doctor(0), "recovery-entries"));
        fs::create_dir_all(sandbox.root.join(".overgit/local/backups")).unwrap();
        assert!(!has_code(&sandbox.doctor(0), "recovery-entries"));
        let status = sandbox.run("status");
        assert!(
            !String::from_utf8(status.stdout)
                .unwrap()
                .contains("recovery-entries")
        );
    }

    #[test]
    fn actual_recovery_entries_are_informational_without_reading_payloads() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own();
        sandbox.write("f", b"secret staged-only recovery bytes\n");
        sandbox.run("add --force f");
        sandbox.write("f", b"current overlay\n");
        sandbox.run("add --force f");
        sandbox.run("commit -m current");
        sandbox.overlay("gc --prune=now");
        let backups = sandbox.root.join(".overgit/local/backups");
        let rescue = fs::read_dir(&backups)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_file(&rescue, "content", b"secret staged-only recovery bytes\n");
        // Malformed metadata and incomplete archive formats remain visible without
        // being parsed, validated, or mistaken for guaranteed recoverable versions.
        fs::write(rescue.join("recovery.json"), b"malformed metadata\n").unwrap();
        fs::create_dir(backups.join("pull-aborted-incomplete")).unwrap();
        fs::write(backups.join("unrecognized-entry"), b"opaque data\n").unwrap();
        let count = fs::read_dir(&backups).unwrap().count();
        let before = sandbox.metadata();
        let report = sandbox.doctor(0);
        let info = row(&report, &serde_json::json!({"code": "recovery-entries"})).unwrap();
        assert_eq!(info["severity"], "info");
        assert_eq!(info["path"], ".overgit/local/backups");
        assert_eq!(info["fixable"], false);
        assert!(
            info["message"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{count} local recovery entries"))
        );
        assert!(
            info["message"]
                .as_str()
                .unwrap()
                .contains("not been validated")
        );
        assert!(info["hint"].as_str().unwrap().contains("recovery inspect"));
        let status = sandbox.run("status --porcelain").json();
        assert!(has_code(&status["problems"], "recovery-entries"));
        assert!(status["warnings"].as_array().unwrap().is_empty());
        let text = String::from_utf8(sandbox.run("status").stdout).unwrap();
        assert!(text.contains("info: recovery-entries"), "{text}");
        assert!(text.contains(".overgit/local/backups"), "{text}");
        assert!(!text.contains("warning: recovery-entries"), "{text}");
        assert!(!text.contains("secret staged-only"), "{text}");
        assert_eq!(sandbox.metadata(), before);
        assert_file(&rescue, "recovery.json", b"malformed metadata\n");
    }

    #[test]
    fn recovery_inventory_reports_symlinks_without_following_them() {
        use std::os::unix::fs::symlink;
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let outside = sandbox.temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("private"), b"outside bytes\n").unwrap();
        let backups = sandbox.root.join(".overgit/local/backups");
        fs::create_dir_all(backups.parent().unwrap()).unwrap();
        symlink(&outside, &backups).unwrap();
        let report = sandbox.doctor(4);
        assert!(has_code(&report, "recovery-storage-unavailable"));
        assert!(!has_code(&report, "recovery-entries"));
        fs::remove_file(&backups).unwrap();
        fs::create_dir(&backups).unwrap();
        symlink(&outside, backups.join("linked-entry")).unwrap();
        let report = sandbox.doctor(4);
        assert!(has_code(&report, "recovery-storage-unsafe"));
        let status = sandbox.run("status --porcelain").json();
        assert!(has_code(&status["problems"], "recovery-storage-unsafe"));
        assert!(
            status["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning
                    .as_str()
                    .unwrap()
                    .contains("recovery-storage-unsafe"))
        );
        assert_file(&outside, "private", b"outside bytes\n");
    }

    #[test]
    fn mixed_status_and_doctor_preserve_modes_flags_and_upstream_diagnostics() {
        use std::os::unix::fs::symlink;
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.write("deleted", b"hidden base\n");
        sandbox.write("ordinary", b"unowned base\n");
        sandbox.commit_base(&["deleted", "ordinary"], "base paths");
        sandbox.write("f", b"saved overlay\n");
        sandbox.write("executable", b"#!/bin/sh\n");
        sandbox.chmod("executable", 0o755);
        symlink("ordinary", sandbox.root.join("link")).unwrap();
        sandbox.write("missing", b"retained saved bytes\n");
        sandbox.run("add f executable link missing");
        sandbox.run("rm deleted");
        sandbox.run("commit -m 'mixed overlay'");
        sandbox.run("detach");
        sandbox.write("f", b"new upstream\n");
        sandbox.commit_base(&["f"], "upstream");
        sandbox.run("attach");
        sandbox.write("f", b"local edit\n");
        fs::remove_file(sandbox.root.join("missing")).unwrap();
        sandbox.chmod("executable", 0o644);
        sandbox.git("update-index --assume-unchanged f");
        sandbox.git("update-index --skip-worktree ordinary");
        let before = sandbox.metadata();
        let report = sandbox.run("status --porcelain").json();
        let files = report["files"].as_array().unwrap();
        let file = |path: &str| files.iter().find(|file| file["path"] == path).unwrap();
        assert_eq!(file("f")["upstream"], "changed");
        assert_eq!(file("f")["dirty"], true);
        assert_eq!(file("missing")["missing"], true);
        assert_eq!(file("missing")["saved"], true);
        assert_eq!(file("executable")["dirty"], true);
        assert_eq!(file("link")["dirty"], false);
        assert_eq!(file("deleted")["missing"], false);
        assert_eq!(file("deleted")["saved"], false);
        let diagnosis = sandbox.doctor(4);
        assert_eq!(report["problems"], diagnosis);
        let codes: Vec<_> = diagnosis
            .as_array()
            .unwrap()
            .iter()
            .map(|finding| (finding["code"].as_str().unwrap(), finding["path"].as_str()))
            .collect();
        assert!(codes.contains(&("assume-unchanged", Some("f"))));
        assert!(codes.contains(&("unowned-skip", Some("ordinary"))));
        assert!(codes.contains(&("worktree-drift", Some("missing"))));
        assert!(codes.contains(&("worktree-drift", Some("executable"))));
        assert_eq!(sandbox.metadata(), before);
        sandbox.cli("doctor --fix", 4);
        sandbox.assert_file("missing", b"retained saved bytes\n");
        sandbox.assert_file("f", b"local edit\n");
        assert_eq!(sandbox.mode("executable") & 0o111, 0o111);
    }

    #[test]
    fn diagnostic_reads_keep_path_specific_filters_and_report_missing_objects() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.write(".gitattributes", b"crlf text eol=crlf\nlf text eol=lf\n");
        sandbox.write("crlf", b"shared base\n");
        sandbox.write("lf", b"shared base\n");
        sandbox.commit_base(&[".gitattributes", "crlf", "lf"], "filtered base");
        sandbox.write("crlf", b"overlay crlf\r\n");
        sandbox.write("lf", b"overlay lf\n");
        sandbox.run("add crlf lf");
        sandbox.run("commit -m 'filtered overlay'");
        let report = sandbox.run("status --porcelain").json();
        assert!(
            report["files"]
                .as_array()
                .unwrap()
                .iter()
                .all(|file| file["upstream"] == "same")
        );
        assert_eq!(sandbox.doctor(0), serde_json::json!([]));
        sandbox.write("lf", b"unique staged object to remove\n");
        sandbox.run("add --force lf");
        let oid = String::from_utf8(sandbox.overlay("rev-parse :lf")).unwrap();
        let oid = oid.trim();
        fs::remove_file(
            sandbox
                .root
                .join(".overgit/gitdir/objects")
                .join(&oid[..2])
                .join(&oid[2..]),
        )
        .unwrap();
        sandbox.cli("status --porcelain", 1);
        let problems = sandbox.doctor(4);
        assert!(
            row(
                &problems,
                &serde_json::json!({"code": "path-unavailable", "path": "lf"})
            )
            .is_some()
        );
    }

    #[test]
    fn staged_base_divergence_is_diagnosed_without_overwriting_staged_content() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own();
        sandbox.git("update-index --no-skip-worktree -- f");
        sandbox.write("f", b"staged base edit\n");
        sandbox.git("add f");
        let staged = sandbox.git("diff --cached --binary");
        let report = sandbox.doctor(4);
        assert!(has_code(&report, "base-index-divergence"));
        sandbox.cli("doctor --fix --porcelain", 4);
        assert_eq!(sandbox.git("diff --cached --binary"), staged);
        assert_eq!(sandbox.git("show :f"), b"staged base edit\n");
    }

    #[test]
    fn ownership_transitions_are_diagnosed_as_explicit_decisions() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own();
        sandbox.commit_file("x", b"private addition\n", "addition");
        sandbox.git("update-index --no-skip-worktree -- f");
        sandbox.git("rm --force f");
        sandbox.write("x", b"upstream addition\n");
        sandbox.commit_base(&["--force", "x"], "base transition");
        let before = sandbox.metadata();
        let report = sandbox.doctor(4);
        assert!(has_code(&report, "upstream-deleted"));
        assert!(has_code(&report, "add-collision"));
        assert_eq!(sandbox.metadata(), before);
    }

    #[test]
    fn sparse_and_busy_base_contexts_are_visible_in_doctor() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.git("config core.sparseCheckout true");
        assert!(has_code(&sandbox.doctor(4), "base-sparse-checkout"));
        sandbox.git("config core.sparseCheckout false");
        let head = sandbox.git("rev-parse HEAD");
        sandbox.write(".git/MERGE_HEAD", &head);
        let before = sandbox.metadata();
        assert!(has_code(&sandbox.doctor(4), "base-operation-in-progress"));
        sandbox.cli("doctor --fix --porcelain", 4);
        assert_eq!(sandbox.metadata(), before);
    }

    #[test]
    fn corrupt_sync_is_structured_in_both_doctor_and_status() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.write(".overgit/local/sync.json", b"{broken");
        let before = sandbox.metadata();
        let doctor = sandbox.doctor(4);
        assert!(has_code(&doctor, "sync-state-invalid"));
        let status = sandbox.run("status --porcelain").json();
        assert!(has_code(&status["problems"], "sync-state-invalid"));
        assert_eq!(sandbox.metadata(), before);
    }

    #[test]
    fn doctor_reports_broken_or_missing_overlay_storage_as_findings() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]);
        assert!(has_code(&sandbox.doctor(4), "overlay-unavailable"));
        sandbox.init();
        sandbox.own();
        fs::remove_file(sandbox.root.join(".overgit/gitdir/HEAD")).unwrap();
        assert!(has_code(&sandbox.doctor(4), "overlay-unavailable"));
        fs::remove_dir_all(sandbox.root.join(".overgit/gitdir")).unwrap();
        let report = sandbox.doctor(4);
        assert!(has_code(&report, "overlay-unavailable"));
        assert!(has_code(&report, "clean-unprotected"));
        sandbox.assert_file("f", b"saved overlay\n");
    }

    #[test]
    fn invalid_indexed_manifest_falls_back_to_valid_head_without_losing_edits() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own();
        sandbox.write(".overgit/manifest.json", b"corrupt indexed manifest\n");
        sandbox.overlay("add --force .overgit/manifest.json");
        sandbox.write("f", b"ordinary local edit\n");
        assert!(has_code(&sandbox.doctor(4), "manifest-invalid"));
        sandbox.run("doctor --fix --porcelain");
        let manifest = crate::support::manifest(&sandbox.root);
        assert_eq!(manifest["entries"]["f"]["kind"], "override");
        assert_eq!(sandbox.run("list --porcelain").stdout, b"override\tf\0");
        sandbox.assert_file("f", b"ordinary local edit\n");
        sandbox.assert_backups(&[b"corrupt indexed manifest\n"]);
    }

    #[test]
    fn explicit_rebuild_recovers_payloads_when_no_manifest_copy_survives() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own();
        sandbox.write("orphan", b"staged orphan payload\n");
        sandbox.overlay("add --force orphan");
        sandbox.overlay("rm --cached .overgit/manifest.json");
        sandbox.overlay("commit -m 'manifest lost'");
        sandbox.write(".overgit/manifest.json", b"invalid working copy\n");
        sandbox.cli("doctor --fix --porcelain", 4);
        sandbox.assert_file(".overgit/manifest.json", b"invalid working copy\n");
        sandbox.run("doctor --fix --rebuild --porcelain");
        let manifest: Value =
            serde_json::from_slice(&sandbox.read(".overgit/manifest.json")).unwrap();
        assert_eq!(manifest["entries"]["f"]["kind"], "override");
        assert_eq!(manifest["entries"]["orphan"]["kind"], "add");
        sandbox.assert_file("orphan", b"staged orphan payload\n");
        assert_eq!(sandbox.overlay("show :f"), b"saved overlay\n");
    }

    #[test]
    fn orphan_ownership_requires_explicit_rebuild() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.write("orphan", b"private orphan\n");
        sandbox.overlay("add --force orphan");
        assert!(has_code(&sandbox.doctor(4), "orphan-overlay-file"));
        sandbox.cli("doctor --fix --porcelain", 4);
        assert!(sandbox.run("list --porcelain").stdout.is_empty());
        sandbox.run("doctor --fix --rebuild --porcelain");
        assert_eq!(sandbox.run("list --porcelain").stdout, b"add\torphan\0");
    }

    #[test]
    fn tracked_managed_ignore_pollution_is_reported_but_plain_comments_are_not() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.write(".gitignore", b"# overgit begin\n/private\n# overgit end\n");
        sandbox.commit_base(&[".gitignore"], "managed rules leaked");
        assert!(has_code(&sandbox.doctor(4), "tracked-ignore-overgit"));
        sandbox.write(
            ".gitignore",
            b"# overgit users keep personal ignores in Git info/exclude\n",
        );
        sandbox.commit_base(&[".gitignore"], "ordinary documentation comment");
        assert!(!has_code(&sandbox.doctor(0), "tracked-ignore-overgit"));
    }

    #[test]
    fn status_exposes_complete_and_interrupted_detach_details() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own();
        let head = String::from_utf8(sandbox.overlay("rev-parse HEAD")).unwrap();
        sandbox.run("detach");
        let report = sandbox.run("status --porcelain").json();
        assert_eq!(report["detach"]["complete"], true);
        assert_eq!(report["detach"]["overlay_head"], head.trim());
        assert_eq!(report["detach"]["paths"], serde_json::json!(["f"]));
        assert_eq!(report["detach"]["restored"], serde_json::json!(["f"]));
        assert!(report["detach"]["started_unix_secs"].is_number());
        let mut marker = report["detach"].clone();
        marker["complete"] = false.into();
        sandbox.write(
            ".overgit/local/detached.json",
            &serde_json::to_vec(&marker).unwrap(),
        );
        let report = sandbox.run("status --porcelain").json();
        assert_eq!(report["detach"]["complete"], false);
        assert!(has_code(&report["problems"], "detach-interrupted"));
    }

    #[test]
    fn case_mismatch_is_reported_without_renaming_or_overwriting_local_bytes() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.own();
        fs::rename(sandbox.root.join("f"), sandbox.root.join("intermediate")).unwrap();
        fs::rename(sandbox.root.join("intermediate"), sandbox.root.join("F")).unwrap();
        sandbox.write("F", b"case renamed local edit\n");
        assert!(has_code(&sandbox.doctor(4), "path-case-mismatch"));
        sandbox.cli("doctor --fix --porcelain", 4);
        sandbox.assert_file("F", b"case renamed local edit\n");
    }

    #[test]
    fn worktree_list_survives_broken_sibling_but_mutations_refuse_unknown_excludes() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let sibling = sandbox.temporary.path().join("sibling");
        sandbox.cli(
            &[
                "worktree",
                "add",
                sibling.to_str().unwrap(),
                "-b",
                "sibling",
            ],
            0,
        );
        fs::write(
            sibling.join(".git"),
            b"gitdir: /definitely/not/a/repository\n",
        )
        .unwrap();
        let listing = sandbox.run("worktree list").stdout;
        let listing = String::from_utf8(listing).unwrap();
        assert!(listing.contains("current"));
        assert!(listing.contains("sibling"));
        assert!(listing.contains("unavailable"));
        sandbox.write("private", b"not yet owned\n");
        let before = sandbox.metadata();
        sandbox.cli("add private", 1);
        assert_eq!(sandbox.metadata(), before);
        sandbox.assert_file("private", b"not yet owned\n");
    }

    #[test]
    fn unrelated_non_utf8_dirty_base_path_remains_reportable_losslessly() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        let oid = sandbox.git("rev-parse HEAD:f");
        let mut record =
            format!("100644 {}\t", std::str::from_utf8(&oid).unwrap().trim()).into_bytes();
        let raw_path = b"non-utf8-\xff";
        record.extend_from_slice(raw_path);
        record.push(0);
        sandbox.git_input(&[], &["update-index", "-z", "--index-info"], &record);
        let before = sandbox.read(".git/index");
        let report = sandbox.run("status --porcelain").json();
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw_path);
        assert!(
            row(
                &report["base_changes"],
                &serde_json::json!({"path_utf8": false, "path_bytes": encoded})
            )
            .is_some()
        );
        assert_eq!(sandbox.read(".git/index"), before);
    }

    #[test]
    fn doctor_fix_rescues_uncommitted_whiteout_content_only_once() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.run("rm f");
        sandbox.run("commit -m whiteout");
        let content = b"uncommitted whiteout\n";
        sandbox.write("f", content);
        sandbox.overlay("add --force f");

        let report = sandbox.doctor(4);
        assert!(has_code(&report, "whiteout-tracked"));
        assert!(has_code(&report, "worktree-drift"));

        sandbox.run("doctor --fix");
        assert!(!sandbox.root.join("f").exists());
        assert!(sandbox.overlay("ls-files --stage -- f").is_empty());

        let backups: Vec<_> = fs::read_dir(sandbox.root.join(".overgit/local/backups"))
            .unwrap()
            .map(|entry| fs::read(entry.unwrap().path().join("content")).unwrap())
            .collect();
        assert_eq!(backups, vec![content.to_vec()]);
    }
}
