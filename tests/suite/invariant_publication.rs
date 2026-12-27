use crate::support;

use std::{
    fs,
    os::unix::{
        fs::{PermissionsExt as _, symlink},
        process::ExitStatusExt as _,
    },
};
use support::{
    OVERGIT, OutputExt as _, Pair, Sandbox, checked, cli_code, command, with_git_wrapper,
    with_input,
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

#[test]
fn commit_ignores_non_executable_hooks_and_hook_named_directories() {
    let repo = Sandbox::new(&[]).initialized();
    repo.own_file("owned", b"ok\n");

    let hooks_dir = repo.root.join(".overgit/gitdir/hooks");
    fs::create_dir_all(&hooks_dir).unwrap();

    // Non-executable pre-commit and reference-transaction hooks must not be bridged or executed.
    let pre = hooks_dir.join("pre-commit");
    fs::write(&pre, b"#!/bin/sh\nexit 99\n").unwrap();
    fs::set_permissions(&pre, fs::Permissions::from_mode(0o644)).unwrap();

    let ref_tx = hooks_dir.join("reference-transaction");
    fs::write(&ref_tx, b"#!/bin/sh\nexit 98\n").unwrap();
    fs::set_permissions(&ref_tx, fs::Permissions::from_mode(0o644)).unwrap();

    // An executable directory named like a hook must also be ignored.
    let post_commit_dir = hooks_dir.join("post-commit");
    fs::create_dir(&post_commit_dir).unwrap();
    fs::set_permissions(&post_commit_dir, fs::Permissions::from_mode(0o755)).unwrap();

    repo.run("commit --no-all -m ignore-non-exec");
    assert_eq!(repo.overlay("show HEAD:owned"), b"ok\n");
}

struct ReferenceHookBridge {
    repo: Sandbox,
    bridge_dir: std::path::PathBuf,
    original_hooks: std::path::PathBuf,
    bridge_hook: std::path::PathBuf,
    overlay_git_dir: std::path::PathBuf,
    valid_commit: String,
    valid_tree: String,
    bad_commit: String,
}

impl ReferenceHookBridge {
    fn new() -> Self {
        let repo = Sandbox::new(&[]).initialized();
        repo.commit_file("owned", b"valid\n", "valid");
        let valid_commit = String::from_utf8_lossy(&repo.overlay("rev-parse HEAD"))
            .trim()
            .to_owned();
        let valid_tree = String::from_utf8_lossy(&repo.overlay("rev-parse HEAD^{tree}"))
            .trim()
            .to_owned();

        let overlay_dir = repo.root.join(".overgit/gitdir");
        let bad_blob_out = with_input(
            repo.command("git")
                .env("GIT_DIR", &overlay_dir)
                .args(["hash-object", "-w", "--stdin"]),
            b"{invalid",
        );
        bad_blob_out.assert_success();
        let bad_blob = bad_blob_out.stdout_text().trim().to_owned();

        let overgit_subtree_out = with_input(
            repo.command("git")
                .env("GIT_DIR", &overlay_dir)
                .arg("mktree"),
            format!("100644 blob {bad_blob}\tmanifest.json\n").as_bytes(),
        );
        overgit_subtree_out.assert_success();
        let overgit_subtree = overgit_subtree_out.stdout_text().trim().to_owned();

        let bad_tree_out = with_input(
            repo.command("git")
                .env("GIT_DIR", &overlay_dir)
                .arg("mktree"),
            format!("040000 tree {overgit_subtree}\t.overgit\n").as_bytes(),
        );
        bad_tree_out.assert_success();
        let bad_tree = bad_tree_out.stdout_text().trim().to_owned();

        let bad_commit_out = with_input(
            repo.command("git").env("GIT_DIR", &overlay_dir).args([
                "commit-tree",
                &bad_tree,
                "-p",
                &valid_commit,
            ]),
            b"forbidden\n",
        );
        bad_commit_out.assert_success();
        let bad_commit = bad_commit_out.stdout_text().trim().to_owned();

        let bridge_dir = repo.temporary.path().join("hook-bridge");
        let original_hooks = repo.temporary.path().join("empty-original-hooks");
        assert!(fs::create_dir_all(&bridge_dir).is_ok());
        assert!(fs::create_dir_all(&original_hooks).is_ok());
        let bridge_hook = bridge_dir.join("reference-transaction");
        assert!(symlink(support::overgit_bin(), &bridge_hook).is_ok());
        let overlay_git_dir = overlay_dir.canonicalize().unwrap_or(overlay_dir);

        Self {
            repo,
            bridge_dir,
            original_hooks,
            bridge_hook,
            overlay_git_dir,
            valid_commit,
            valid_tree,
            bad_commit,
        }
    }

    fn run(
        &self,
        phase: &str,
        stdin: &[u8],
        with_root: bool,
        git_dir: &std::path::Path,
        validated_tree: Option<&str>,
        replace_base: Option<&str>,
    ) -> std::process::Output {
        let mut cmd = command(&self.bridge_hook.to_string_lossy(), &self.repo.root);
        cmd.env("OVERGIT_COMMIT_ORIGINAL_HOOKS", &self.original_hooks)
            .env("OVERGIT_COMMIT_HOOK_BRIDGE", &self.bridge_dir)
            .env("GIT_DIR", git_dir)
            .env("OVERGIT_EXPECTED_GIT_DIR", &self.overlay_git_dir)
            .arg(phase);
        if with_root {
            cmd.env("OVERGIT_COMMIT_WORKTREE", &self.repo.root);
        }
        if let Some(tree) = validated_tree {
            cmd.env("OVERGIT_VALIDATED_TREE", tree);
        }
        if let Some(base) = replace_base {
            cmd.env("GIT_REPLACE_REF_BASE", base);
        }
        with_input(&mut cmd, stdin)
    }
}

#[test]
fn reference_transaction_hook_bridge_gates_phases_and_fast_path() {
    let bridge = ReferenceHookBridge::new();
    let zero = "0".repeat(40);
    let bad_head = format!("{} {} HEAD\n", bridge.valid_commit, bridge.bad_commit);
    let valid_head = format!("{zero} {} HEAD\n", bridge.valid_commit);
    let deletion = format!("{} {zero} refs/heads/old\n", bridge.valid_commit);

    // Non-"prepared" phases skip validation completely even with a forbidden commit and no ROOT.
    for phase in ["committed", "aborted"] {
        bridge
            .run(
                phase,
                bad_head.as_bytes(),
                false,
                &bridge.overlay_git_dir,
                None,
                None,
            )
            .assert_success();
    }

    // "prepared" with matching VALIDATED_TREE takes fast path and succeeds WITHOUT ROOT.
    bridge
        .run(
            "prepared",
            valid_head.as_bytes(),
            false,
            &bridge.overlay_git_dir,
            Some(&bridge.valid_tree),
            None,
        )
        .assert_success();

    // "prepared" with deletion-only record skips both fast-path rev-parse and Repo::discover WITHOUT ROOT.
    bridge
        .run(
            "prepared",
            deletion.as_bytes(),
            false,
            &bridge.overlay_git_dir,
            Some("not-a-valid-oid"),
            None,
        )
        .assert_success();

    // "prepared" with mismatching VALIDATED_TREE falls back to full validation and rejects forbidden commit.
    let rejected = bridge.run(
        "prepared",
        bad_head.as_bytes(),
        true,
        &bridge.overlay_git_dir,
        Some(&bridge.valid_tree),
        None,
    );
    assert!(
        !rejected.status.success(),
        "expected forbidden HEAD commit to be rejected"
    );
}

#[test]
fn reference_transaction_hook_bridge_filters_fallback_refs_and_other_repos() {
    let bridge = ReferenceHookBridge::new();
    let zero = "0".repeat(40);
    let bad_branch = format!(
        "{} {} refs/heads/main\n",
        bridge.valid_commit, bridge.bad_commit
    );
    let bad_tag = format!("{zero} {} refs/tags/other\n", bridge.bad_commit);

    // Unrelated ref succeeds under fallback validation while overlay branch fails.
    bridge
        .run(
            "prepared",
            bad_tag.as_bytes(),
            true,
            &bridge.overlay_git_dir,
            Some(&bridge.valid_tree),
            Some("refs/custom-replace/"),
        )
        .assert_success();

    let rejected_branch = bridge.run(
        "prepared",
        bad_branch.as_bytes(),
        true,
        &bridge.overlay_git_dir,
        Some(&bridge.valid_tree),
        Some("refs/custom-replace/"),
    );
    assert!(
        !rejected_branch.status.success(),
        "expected forbidden overlay branch commit to be rejected"
    );

    // A different repository's GIT_DIR (base .git) during fallback is not validated against overlay rules.
    let base_git_dir = bridge.repo.root.join(".git").canonicalize().unwrap();
    let base_head = String::from_utf8(bridge.repo.git("rev-parse HEAD"))
        .unwrap()
        .trim()
        .to_owned();
    let base_record = format!("{zero} {base_head} HEAD\n");
    bridge
        .run(
            "prepared",
            base_record.as_bytes(),
            true,
            &base_git_dir,
            None,
            None,
        )
        .assert_success();
}
