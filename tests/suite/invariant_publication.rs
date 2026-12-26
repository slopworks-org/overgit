use crate::support;

use std::{fs, os::unix::process::ExitStatusExt as _};
use support::{
    OVERGIT, OutputExt as _, Pair, Sandbox, checked, cli_code, command, with_git_wrapper,
};

#[test]
fn directory_ignore_negations_are_checked_before_accepting_ownership() {
    let repo = Sandbox::new(&[("dir/.gitignore", b"!*.md\n")]).initialized();
    repo.write("dir/notes.md", b"draft");
    let before = repo.metadata();
    repo.cli("add dir/notes.md", 1);
    assert_eq!(repo.metadata(), before);
    repo.assert_file("dir/notes.md", b"draft");
    repo.write("dir/.gitignore", b"*.md\n");
    repo.run("add dir/notes.md");
    assert_eq!(repo.git("check-ignore -- dir/notes.md"), b"dir/notes.md\n");

    let fresh = Sandbox::new(&[(".gitignore", b"!.overgit/\n")]);
    fresh.cli("init", 1);
    fresh.assert_paths(&[], &[".overgit/gitdir", ".overgit/.git"]);

    let global = Sandbox::new(&[(".gitignore", b"!*.md\n")]).initialized();
    global.write(".git/user-excludes", b"/drafts/\n");
    global.git("config core.excludesFile .git/user-excludes");
    global.write("drafts/notes.md", b"draft");
    global.run("add drafts/notes.md");
    assert!(global.git("status --porcelain -uall").is_empty());
}

#[test]
fn attach_checks_the_ignore_rules_it_will_install() {
    let repo = Sandbox::new(&[(".gitignore", b"!*.md\n")]).initialized();
    repo.own_file(".gitignore", b"# overlay\n");
    repo.commit_file("notes.md", b"private", "own");
    repo.run("detach");
    repo.assert_file(".gitignore", b"!*.md\n");
    repo.cli("attach --dry-run", 4);
    repo.run("attach");
    repo.assert_file("notes.md", b"private");
    assert!(repo.git("status --porcelain -uall").is_empty());

    repo.write(".gitignore", b"!*.md\n");
    repo.overlay("add -f .gitignore");
    repo.write(".gitignore", b"# overlay\n");
    let before = repo.metadata();
    for action in ["attach --dry-run", "attach"] {
        repo.cli(action, 1);
        assert_eq!(repo.metadata(), before);
        repo.assert_file(".gitignore", b"# overlay\n");
        assert!(repo.git("status --porcelain -uall").is_empty());
    }
}

#[test]
fn failed_pull_restores_the_original_effective_ignore_rules() {
    let repo = Sandbox::new(&[(".gitignore", b"# base\n"), ("x.md", b"base")]).initialized();
    repo.commit_file("x.md", b"private", "own");
    let directory = repo.temporary.path().join("reader");
    support::clone_base(repo.temporary.path(), &repo.root, &directory);
    support::git_ok(&directory, "rm x.md");
    support::git_ok(&directory, "commit -m removal");
    let remote = repo.root.join(".overgit/gitdir");
    cli_code(&directory, &["clone", remote.to_str().unwrap()], 0);
    repo.commit_file(".gitignore", b"!*.md\n", "include-markdown");
    let head = cli_code(&directory, "git rev-parse HEAD", 0).stdout;
    cli_code(&directory, "pull --ff-only", 1);
    assert_eq!(cli_code(&directory, "git rev-parse HEAD", 0).stdout, head);
    support::assert_file(&directory, "x.md", b"private");
    support::assert_file(&directory, ".gitignore", b"# base\n");
    assert!(support::git_ok(&directory, "status --porcelain -uall").is_empty());
}

#[test]
fn a_rejecting_pre_commit_hook_keeps_its_staged_edits() {
    let repo = Sandbox::new(&[]).initialized();
    repo.own_file("owned", b"original");
    let head = repo.overlay("rev-parse HEAD");
    let hook = ".overgit/gitdir/hooks/pre-commit";
    repo.write(
        hook,
        br#"#!/bin/sh
oid=$(printf formatted | git hash-object -w --stdin) || exit 2
git update-index --cacheinfo "100644,$oid,owned" || exit 2
exit 1
"#,
    );
    repo.chmod(hook, 0o755);
    repo.cli("commit --no-all -m rejected", 1);
    assert_eq!(repo.overlay("show :owned"), b"formatted");
    assert_eq!(repo.overlay("rev-parse HEAD"), head);
    repo.assert_file("owned", b"original");
}

#[test]
fn commit_validates_successful_hook_edits_and_chains_reference_hooks() {
    let repo = Sandbox::new(&[]).initialized();
    repo.own_file("owned", b"before formatting");
    repo.overlay("config core.hooksPath .overgit/custom-hooks");
    let pre = ".overgit/custom-hooks/pre-commit";
    let reference = ".overgit/custom-hooks/reference-transaction";
    repo.write(
        pre,
        b"#!/bin/sh\nprintf generated > sidecar\ngit add -f sidecar\n",
    );
    repo.chmod(pre, 0o755);
    repo.write(reference, b"#!/bin/sh\nprintf '%s\\n' \"$1\" >> .overgit/local/ref-log\ncat >> .overgit/local/ref-log\n");
    repo.chmod(reference, 0o755);
    let before = repo.overlay("rev-parse HEAD");
    repo.reject("commit --no-all -m invalid");
    assert_eq!(repo.overlay("rev-parse HEAD"), before);
    assert_eq!(repo.overlay("show :sidecar"), b"generated");
    repo.overlay("update-index --force-remove -- sidecar");
    repo.write(
        ".overgit/hook-helper",
        b"printf formatted > owned\ngit add -f owned\n",
    );
    repo.write(
        pre,
        br#"#!/bin/sh
test "$(git rev-parse --git-path hooks)" = ".overgit/custom-hooks" || exit 5
. "$(dirname "$0")/../hook-helper"
"#,
    );
    repo.run("commit --no-all -m format");
    assert_eq!(repo.overlay("show HEAD:owned"), b"formatted");
    let log = String::from_utf8(repo.read(".overgit/local/ref-log")).unwrap();
    assert!(log.contains("prepared\n"));
    assert!(log.contains("committed\n"));
    assert!(log.contains("refs/heads/main"));
}

#[test]
fn pre_commit_hook_mutating_manifest_or_dropping_payload_is_rejected() {
    let repo = Sandbox::new(&[]).initialized();
    repo.own_file("owned", b"valid payload");
    let head = repo.overlay("rev-parse HEAD");
    let hook = ".overgit/gitdir/hooks/pre-commit";

    // Case 1: pre-commit hook corrupts staged manifest after initial tree passed validation.
    repo.write(
        hook,
        b"#!/bin/sh\nprintf '{invalid' > .overgit/manifest.json\ngit add -f .overgit/manifest.json\n",
    );
    repo.chmod(hook, 0o755);
    repo.reject("commit --no-all -m corrupt-manifest");
    assert_eq!(repo.overlay("rev-parse HEAD"), head);

    // Restore valid manifest, then test dropping an owned payload in pre-commit.
    repo.overlay("checkout HEAD -- .overgit/manifest.json");
    repo.own_file("owned", b"valid payload");
    repo.write(
        hook,
        b"#!/bin/sh\ngit update-index --force-remove -- owned\n",
    );
    repo.chmod(hook, 0o755);
    repo.reject("commit --no-all -m drop-payload");
    assert_eq!(repo.overlay("rev-parse HEAD"), head);
}

#[test]
fn pre_commit_hook_creating_replace_ref_for_manifest_is_rejected() {
    let repo = Sandbox::new(&[]).initialized();
    repo.own_file("owned", b"valid payload");
    let head = repo.overlay("rev-parse HEAD");
    let hook = ".overgit/gitdir/hooks/pre-commit";
    repo.write(
        hook,
        br#"#!/bin/sh
manifest_oid=$(git rev-parse :.overgit/manifest.json) || exit 2
bad_oid=$(printf '{invalid' | git hash-object -w --stdin) || exit 2
git replace "$manifest_oid" "$bad_oid" || exit 2
"#,
    );
    repo.chmod(hook, 0o755);
    repo.reject("commit --no-all -m replace-manifest");
    assert_eq!(repo.overlay("rev-parse HEAD"), head);
}

#[test]
fn initialization_validates_the_commit_after_global_hooks_run() {
    let repo = Sandbox::new(&[]);
    let hooks = repo.temporary.path().join("user-hooks");
    fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("pre-commit");
    fs::write(
        &hook,
        b"#!/bin/sh\nprintf generated > sidecar\ngit add -f sidecar\n",
    )
    .unwrap();
    fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let out = repo
        .command(OVERGIT)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.hooksPath")
        .env("GIT_CONFIG_VALUE_0", &hooks)
        .arg("init")
        .output()
        .unwrap();
    assert!(!out.status.success());
    repo.cli("git rev-parse --verify --quiet HEAD", 1);
    assert_eq!(repo.overlay("show :sidecar"), b"generated");
    repo.overlay("update-index --force-remove -- sidecar");
    repo.run("commit --no-all -m finish");
}

#[test]
fn native_staging_cannot_publish_an_invalid_tree_after_commit_validation() {
    let repo = Sandbox::new(&[]).initialized();
    repo.own_file("owned", b"staged");
    repo.write("late", b"separate native edit");
    let head = repo.overlay("rev-parse HEAD");
    let out = repo
        .wrapped_cli(
            r#"
case " $* " in *" commit -m snapshot "*)
    (unset GIT_INDEX_FILE; "$REAL_GIT" add --force late) || exit 70
    touch "$MARK"
    ;;
esac"#,
        )
        .env("MARK", repo.temporary.path().join("attempted"))
        .args(["commit", "--no-all", "-m", "snapshot"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(repo.temporary.path().join("attempted").exists());
    assert_eq!(repo.overlay("rev-parse HEAD"), head);
    assert_eq!(repo.overlay("show :late"), b"separate native edit");
    repo.assert_file("late", b"separate native edit");
}

#[test]
fn pull_recovers_its_own_stale_lock_on_either_side_of_ref_publication() {
    for after in [false, true] {
        let pair = Pair::new();
        let dest = &pair.destination;
        Pair::commit(&pair.source, b"incoming\n", "incoming");
        let interrupted = with_git_wrapper(
            command(OVERGIT, dest),
            pair.temporary.path(),
            r#"
case " $* " in *" update-ref --stdin "*)
    if [ "$GIT_WORK_TREE" = "$DEST" ]; then
        if [ "$AFTER" = yes ]; then "$REAL_GIT" "$@" || exit $?; fi
        kill -TERM "$PPID"; exit 1
    fi ;;
esac"#,
        )
        .env("DEST", dest.canonicalize().unwrap())
        .env("AFTER", if after { "yes" } else { "no" })
        .args(["pull", "--ff-only"])
        .output()
        .unwrap();
        assert_eq!(interrupted.status.signal(), Some(15));
        assert!(dest.join(".overgit/gitdir/index.lock").exists());
        cli_code(dest, "pull --abort", 0);
        assert!(!dest.join(".overgit/gitdir/index.lock").exists());
        let expected = if after {
            b"incoming\n".as_slice()
        } else {
            b"common overlay\n"
        };
        support::assert_file(dest, "f", expected);
        assert_eq!(cli_code(dest, "git show HEAD:f", 0).stdout, expected);
        assert_eq!(cli_code(dest, "git show :f", 0).stdout, expected);
    }
}

#[test]
fn pull_checks_the_checkout_under_prepared_reference_locks() {
    let pair = Pair::new();
    let dest = &pair.destination;
    Pair::commit(&pair.source, b"incoming\n", "incoming");
    let attempted = pair.temporary.path().join("switched");
    let out = with_git_wrapper(
        command(OVERGIT, dest),
        pair.temporary.path(),
        r#"
case " $* " in *" update-ref --stdin "*)
    if [ "$GIT_WORK_TREE" = "$DEST" ] && "$REAL_GIT" switch -c adjacent; then touch "$MARK"; fi ;;
esac"#,
    )
    .env("DEST", dest.canonicalize().unwrap())
    .env("MARK", &attempted)
    .args(["pull", "--ff-only"])
    .output()
    .unwrap();
    let expected = if attempted.exists() {
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(
            cli_code(dest, "git branch --show-current", 0).stdout,
            b"adjacent\n"
        );
        b"common overlay\n".as_slice()
    } else {
        out.assert_success();
        b"incoming\n"
    };
    assert_eq!(cli_code(dest, "git show HEAD:f", 0).stdout, expected);
    assert_eq!(cli_code(dest, "git show :f", 0).stdout, expected);
    support::assert_file(dest, "f", expected);
}

#[test]
fn clone_retry_and_isolated_pull_honor_the_user_default_remote_name() {
    let source = Sandbox::new(&[]).initialized();
    source.commit_file("note", b"shared", "own");
    let dest = source.temporary.path().join("reader");
    fs::create_dir(&dest).unwrap();
    let remote = source.root.join(".overgit/gitdir");
    for action in [
        vec![
            "clone",
            remote.to_str().unwrap(),
            "--base",
            source.root.to_str().unwrap(),
        ],
        vec![
            "clone",
            remote.to_str().unwrap(),
            "--base",
            source.root.to_str().unwrap(),
        ],
        vec!["pull", "--ff-only"],
    ] {
        checked(
            command(OVERGIT, &dest)
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "clone.defaultRemoteName")
                .env("GIT_CONFIG_VALUE_0", "upstream")
                .args(action),
            0,
        );
    }
    support::assert_file(&dest, "note", b"shared");
}
