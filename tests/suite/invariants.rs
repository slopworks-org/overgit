use crate::support;

use std::{fs, os::unix::process::ExitStatusExt as _};
use support::{OutputExt as _, Sandbox, checked, manifest};

const MANIFEST: &str = ".overgit/manifest.json";

fn replay_while_native_git_stages(repo: &Sandbox, action: &[&str], path: &str) {
    let mark = repo.temporary.path().join("base-stage-attempt");
    let staged = repo.temporary.path().join("base-stage-succeeded");
    checked(
        repo.wrapped_cli(
            r#"
case " $* " in *" ls-files -v -z "*)
    if [ -z "$GIT_DIR" ] && [ ! -e "$MARK" ]; then
        "$REAL_GIT" "$@" || exit $?
        touch "$MARK"
        if "$REAL_GIT" add -f -- "$LEAF"; then touch "$STAGED"; fi
        exit 0
    fi ;;
esac"#,
        )
        .env("MARK", &mark)
        .env("STAGED", &staged)
        .env("LEAF", path)
        .args(action),
        0,
    );
    assert!(mark.exists());
    assert!(!staged.exists());
    assert!(repo.git(&["ls-files", "--", path]).is_empty());
}

#[test]
fn contradictory_duplicate_manifest_owners_are_rejected_before_use() {
    let repo = Sandbox::new(&[]).initialized();
    repo.commit_file("note", b"saved", "own");
    repo.write(MANIFEST, br#"{"version":2,"entries":{"note":{"kind":"delete","base":{"mode":"100644","data":"eA=="}},"note":{"kind":"add","base":null}}}"#);
    let before = repo.metadata();
    for action in ["list", "attach"] {
        repo.cli(action, 1);
        assert_eq!(repo.metadata(), before);
        repo.assert_file("note", b"saved");
    }
}

#[test]
fn newly_tracked_base_work_is_checked_before_mutation_replay_writes() {
    let repo = Sandbox::new(&[]).initialized();
    repo.write("p", b"before interrupted add");
    let killed = repo
        .wrapped_cli(
            r#"
case " $* " in *" update-index --add --cacheinfo "*)
    "$REAL_GIT" "$@" || exit $?; kill -KILL "$PPID"; exit 0 ;;
esac"#,
        )
        .args(["add", "p"])
        .output()
        .unwrap();
    assert_eq!(killed.status.signal(), Some(9));
    repo.write("p", b"new base work");
    repo.git("add -f p");
    let before = repo.metadata();
    repo.cli("doctor --fix", 1);
    repo.assert_file("p", b"new base work");
    assert_eq!(repo.metadata(), before);
    repo.assert_paths(&[".overgit/local/mutation.json"], &[]);
    repo.git("reset -- p");
    replay_while_native_git_stages(&repo, &["doctor", "--fix"], "p");
    repo.assert_file("p", b"before interrupted add");
    assert!(!repo.root.join(".overgit/local/backups").exists());
}

#[test]
fn aborting_sync_checks_new_base_membership_before_restoring_private_work() {
    let repo = Sandbox::new(&[("f", b"fork\n")]).initialized();
    repo.own_file("extra", b"private");
    repo.commit_file("f", b"ours\n", "own");
    repo.upstream(&[("f", Some(b"theirs\n"))]);
    repo.cli("sync", 3);
    repo.write("extra", b"new base work");
    repo.git("add -f extra");
    let before = repo.metadata();
    repo.cli("sync --abort", 1);
    assert_eq!(repo.metadata(), before);
    repo.assert_file("extra", b"new base work");
    repo.assert_paths(&[".overgit/local/sync.json"], &[]);
    repo.git("reset HEAD -- extra");
    replay_while_native_git_stages(&repo, &["sync", "--abort"], "extra");
    repo.assert_file("extra", b"private");
    assert!(!repo.root.join(".overgit/local/backups").exists());
}

#[test]
fn restaging_an_addition_preserves_its_absent_fork_until_resolution() {
    let repo = Sandbox::new(&[]).initialized();
    repo.commit_file("note", b"private\n", "add");
    repo.upstream(&[("note", Some(b"now tracked\n"))]);
    repo.write("note", b"revised private\n");
    repo.run("add --force note");
    assert_eq!(manifest(&repo.root)["entries"]["note"]["kind"], "add");
    repo.cli("sync", 3);
    assert_eq!(
        repo.run("sync --inspect note").json()["situation"],
        "collision"
    );
}

#[test]
fn taking_upstream_releases_text_and_binary_overrides_to_the_base() {
    let repo = Sandbox::new(&[("f", b"fork\n"), ("bin", b"fork\0")]).initialized();
    repo.own_file("f", b"ours\n");
    repo.commit_file("bin", b"ours\0", "own");
    repo.upstream(&[("f", Some(b"theirs\n")), ("bin", Some(b"theirs\0"))]);
    repo.cli("sync", 3);
    repo.run("resolve --take-upstream f bin");
    assert_eq!(manifest(&repo.root)["entries"], serde_json::json!({}));
    assert!(repo.overlay("ls-files -- f bin").is_empty());
    assert_eq!(repo.git("ls-files -v -- f bin"), b"H bin\nH f\n");
    repo.assert_file("f", b"theirs\n");
    repo.assert_file("bin", b"theirs\0");
}

#[test]
fn sync_recovery_is_bound_to_the_original_overlay_checkout() {
    let repo = Sandbox::new(&[("f", b"fork\n")]).initialized();
    repo.commit_file("f", b"ours\n", "own");
    repo.upstream(&[("f", Some(b"theirs\n"))]);
    repo.cli("sync", 3);
    repo.overlay("switch -c alternate");
    for advance in [false, true] {
        if advance {
            repo.overlay("commit --allow-empty -m independent");
        }
        let before = repo.files([
            ".overgit/local/sync.json",
            ".overgit/gitdir/index",
            MANIFEST,
            "f",
        ]);
        for action in ["resolve --keep f", "sync --abort"] {
            repo.cli(action, 1);
            assert_eq!(
                repo.files([
                    ".overgit/local/sync.json",
                    ".overgit/gitdir/index",
                    MANIFEST,
                    "f"
                ]),
                before
            );
        }
    }
    repo.overlay("switch main");
    repo.run("sync --abort");
    repo.assert_file("f", b"ours\n");
}

#[test]
fn sync_keeps_the_checkout_that_supplied_its_merge_inputs() {
    let repo = Sandbox::new(&[("f", b"fork\n")]).initialized();
    repo.commit_file("f", b"ours\n", "own");
    repo.overlay("switch -c adjacent");
    repo.write("f", b"peer\n");
    repo.commit_file("extra", b"peer-only", "peer");
    repo.overlay("switch main");
    repo.upstream(&[("f", Some(b"theirs\n"))]);
    let before = repo.ownership_state();
    let mark = repo.temporary.path().join("attempted");
    checked(
        repo.wrapped_cli(
            r#"
case " $* " in *" merge-file -p "*)
    touch "$MARK"
    (unset GIT_INDEX_FILE; GIT_DIR="$ROOT/.overgit/gitdir" GIT_WORK_TREE="$ROOT" "$REAL_GIT" switch adjacent) ;;
esac"#,
        )
        .env("MARK", &mark)
        .env("ROOT", &repo.root)
        .arg("sync"),
        3,
    );
    assert!(mark.exists());
    assert_eq!(repo.overlay("branch --show-current"), b"main\n");
    repo.run("sync --abort");
    assert_eq!(repo.ownership_state(), before);
    repo.assert_paths(&[], &["extra"]);
    repo.assert_file("f", b"ours\n");
}

#[test]
fn mutation_recovery_checks_the_branch_even_at_the_same_commit() {
    let repo = Sandbox::new(&[]).initialized();
    repo.write("p", b"before interrupted add");
    let killed = repo
        .wrapped_cli(
            r#"
case " $* " in *" update-index --add --cacheinfo "*)
    "$REAL_GIT" "$@" || exit $?
    kill -KILL "$PPID"; exit 0 ;;
esac"#,
        )
        .args(["add", "p"])
        .output()
        .unwrap();
    assert_eq!(killed.status.signal(), Some(9));
    repo.overlay("switch -c sibling");
    let before = repo.ownership_state();
    repo.cli("doctor --fix", 1);
    assert_eq!(repo.ownership_state(), before);
    repo.assert_paths(&[".overgit/local/mutation.json"], &[]);
    repo.overlay("switch main");
    repo.run("doctor --fix");
    repo.assert_file("p", b"before interrupted add");
}

#[test]
fn intent_to_add_is_staged_base_work_in_all_ownership_preflights() {
    let repo = Sandbox::new(&[]).initialized();
    repo.write("dir/notes", b"draft");
    repo.git("add -N dir/notes");
    let before = repo.metadata();
    for action in ["add dir/notes", "rm dir", "rm --pattern notes"] {
        repo.cli(action, 1);
        repo.assert_file("dir/notes", b"draft");
        assert_eq!(repo.metadata(), before);
    }
}

#[test]
fn staged_only_commits_validate_the_staged_manifest_and_payloads() {
    let repo = Sandbox::new(&[]).initialized();
    repo.own_file("p", b"saved");
    let good = repo.read(MANIFEST);
    let head = repo.overlay("rev-parse HEAD");
    repo.overlay("update-index --force-remove -- .overgit/manifest.json");
    repo.cli("commit --no-all -m missing", 1);
    repo.overlay("add .overgit/manifest.json");
    repo.write("orphan", b"staged separately");
    repo.overlay("add -f orphan");
    repo.cli("commit --no-all -m orphan", 1);
    repo.overlay("update-index --force-remove -- orphan p");
    repo.cli("commit --no-all -m incomplete", 1);
    assert_eq!(repo.overlay("rev-parse HEAD"), head);
    repo.overlay("add -f p");
    repo.write(MANIFEST, b"unstaged draft");
    repo.run("commit --no-all -m valid");
    assert_eq!(repo.overlay("show HEAD:.overgit/manifest.json"), good);
    repo.assert_file(MANIFEST, b"unstaged draft");
}

#[test]
fn a_failed_commit_preparation_does_not_leave_half_the_paths_staged() {
    let repo = Sandbox::new(&[]).initialized();
    repo.own_file("a", b"old a");
    repo.commit_file("z", b"old z", "original");
    let before = repo.overlay("ls-files --stage -z");
    repo.write("a", b"edit a");
    fs::remove_file(repo.root.join("z")).unwrap();
    repo.write("z/child", b"obstruction");
    repo.cli("commit -m blocked", 1);
    assert_eq!(repo.overlay("ls-files --stage -z"), before);
    repo.assert_file("a", b"edit a");
    repo.assert_file("z/child", b"obstruction");
}

#[test]
fn malformed_exclude_delimiters_preserve_the_entire_file() {
    let repo = Sandbox::new(&[]).initialized();
    repo.write("p", b"private");
    for damaged in [
        &b"# user\n# overgit end\n"[..],
        b"# overgit begin\n# overgit begin\n/user-rule\n# overgit end\n",
    ] {
        repo.write(".git/info/exclude", damaged);
        let before = repo.metadata();
        repo.cli("add p", 1);
        assert_eq!(repo.metadata(), before);
    }
}

#[test]
fn attach_refuses_file_created_after_planning_its_replacement() {
    let repo = Sandbox::new(&[]).initialized();
    repo.commit_file("note", b"saved", "own");
    fs::remove_file(repo.root.join("note")).unwrap();
    checked(
        repo.wrapped_cli(
            r#"
case " $* " in *" worktree list --porcelain -z "*) printf late > note ;; esac"#,
        )
        .arg("attach"),
        1,
    );
    repo.assert_file("note", b"late");
    assert!(!repo.root.join(".overgit/local/backups").exists());
    repo.run("attach --force");
    repo.assert_file("note", b"saved");
}

#[test]
fn status_and_doctor_report_the_owned_source_of_an_upstream_rename() {
    let repo = Sandbox::new(&[("old", b"unchanged")]).initialized();
    repo.commit_file("old", b"private", "own");
    let upstream = repo.bare_remote("base.git");
    repo.git(&["remote", "add", "origin", upstream.to_str().unwrap()]);
    repo.git("push -u origin main");
    let writer = repo.temporary.path().join("upstream");
    support::clone_base(repo.temporary.path(), &upstream, &writer);
    support::git_ok(&writer, "mv old new");
    support::git_ok(&writer, "commit -m rename");
    support::git_ok(&writer, "push");
    repo.git("fetch");
    repo.git("config diff.renames true");
    let status = repo.run("status --porcelain").json();
    assert_eq!(status["pull_blocked"], serde_json::json!(["old"]));
    assert!(
        support::row(
            &status["problems"],
            &serde_json::json!({"code":"base-pull-owned","path":"old"})
        )
        .is_some()
    );
}
