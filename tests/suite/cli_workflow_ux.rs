use crate::support;

use std::{
    path::{Path, PathBuf},
    process::Output,
};
use support::{OutputExt as _, Sandbox, cli, cli_code, git, git_ok, write};

fn attach_upstream(sandbox: &Sandbox) -> PathBuf {
    let writer = sandbox.temporary.path().join("upstream");
    let writer_path = writer.to_string_lossy();
    git_ok(&sandbox.root, &["clone", ".", writer_path.as_ref()]);
    git_ok(
        &sandbox.root,
        &["remote", "add", "origin", writer_path.as_ref()],
    );
    git_ok(&sandbox.root, "fetch origin");
    git_ok(&sandbox.root, "branch --set-upstream-to=origin/main");
    writer
}

fn commit_all(root: &Path, message: &str) {
    git_ok(root, "add --all");
    git_ok(root, &["commit", "-m", message]);
}

fn assert_no_overgit_hint(output: &Output, label: &str) {
    assert!(
        !output.stdout_text().contains("overgit:"),
        "{label} stdout: {}",
        output.stdout_text()
    );
    assert!(
        !output.stderr_text().contains("overgit:"),
        "{label} stderr: {}",
        output.stderr_text()
    );
}

#[test]
fn base_pull_auto_syncs_clean_and_conflicted_and_respects_quiet() {
    let sandbox = Sandbox::new(&[
        ("owned", b"line 1\nline 2\nline 3\n"),
        ("other", b"base other\n"),
    ])
    .initialized();
    let writer = attach_upstream(&sandbox);
    let control = sandbox.temporary.path().join("plain");
    git_ok(&writer, &["clone", ".", control.to_str().unwrap()]);
    sandbox.commit_file("owned", b"overlay 1\nline 2\nline 3\n", "overlay");

    // Clean 3-way merge auto-syncs and preserves exact Git stdout.
    write(&writer, "owned", b"line 1\nline 2\nupstream 3\n");
    commit_all(&writer, "clean upstream change");
    let expected = git_ok(&control, "pull");

    let output = sandbox.run("base pull");
    assert_eq!(output.stdout, expected);
    assert!(
        output
            .stderr_text()
            .contains("overgit: synced 1 owned path."),
        "{}",
        output.stderr_text()
    );
    sandbox.assert_file("owned", b"overlay 1\nline 2\nupstream 3\n");

    // Quiet mode auto-syncs silently.
    write(&writer, "owned", b"line 1\nline 2\nupstream 3b\n");
    commit_all(&writer, "clean upstream change 2");
    let quiet = sandbox.run("-q base pull");
    assert_no_overgit_hint(&quiet, "-q base pull");
    sandbox.assert_file("owned", b"overlay 1\nline 2\nupstream 3b\n");

    // Conflicted upstream change exits 3 with resolve guidance on stderr.
    write(
        &writer,
        "owned",
        b"upstream conflict 1\nline 2\nupstream 3b\n",
    );
    commit_all(&writer, "conflicting upstream change");
    let conflict = cli_code(&sandbox.root, "base pull", 3);
    assert!(
        conflict.stderr_text().contains("overgit resolve"),
        "{}",
        conflict.stderr_text()
    );
    assert!(
        !conflict.stdout_text().contains("synced")
            && !conflict.stdout_text().contains("sync aborted"),
        "base pull must not leak overgit stdout: {}",
        conflict.stdout_text()
    );
    sandbox.run("sync --abort");
}

#[test]
fn base_pull_stays_quiet_when_no_explicit_owned_path_changed() {
    let sandbox = Sandbox::new(&[
        ("owned", b"base\n"),
        ("other", b"base other\n"),
        ("rules/old", b"old rule\n"),
        ("docs/SPEC.md", b"spec 1\n"),
    ])
    .initialized();
    let writer = attach_upstream(&sandbox);
    sandbox.commit_file("owned", b"overlay\n", "overlay");
    sandbox.run("rm rules");
    sandbox.run("rm --pattern SPEC.md");
    write(&sandbox.root, "rules/mine", b"private rule\n");
    sandbox.run("add rules/mine");
    sandbox.run("commit -m masks");

    // Already up to date.
    let up_to_date = sandbox.run("base pull");
    assert_no_overgit_hint(&up_to_date, "up-to-date base pull");

    // Upstream changes only an unrelated file, a file under an opaque dir, and a pattern-masked file.
    write(&writer, "other", b"updated other\n");
    write(&writer, "rules/new", b"new upstream rule\n");
    write(&writer, "nested/SPEC.md", b"new spec\n");
    commit_all(&writer, "non-owned changes");

    let output = sandbox.run("base pull");
    assert_no_overgit_hint(&output, "non-owned base pull");
}

#[test]
fn base_switch_reset_and_merge_hint_including_add_collision_and_quiet_on_return() {
    let sandbox = Sandbox::new(&[("owned", b"base\n"), ("other", b"base other\n")]).initialized();
    let root = &sandbox.root;
    let base_commit = String::from_utf8(git_ok(root, "rev-parse HEAD"))
        .unwrap()
        .trim()
        .to_owned();

    sandbox.commit_file("owned", b"overlay\n", "overlay override");
    write(root, "added", b"overlay addition\n");
    sandbox.run("add added");
    sandbox.run("commit -m add");

    // Create a topic branch that modifies `owned` and collides with `added`.
    sandbox.run("base switch -c topic");
    sandbox.run("detach");
    write(root, "owned", b"topic owned\n");
    write(root, "added", b"topic collision\n");
    git_ok(root, "add --all");
    git_ok(root, "commit -m topic");
    sandbox.run("attach");
    let topic_commit = String::from_utf8(git_ok(root, "rev-parse HEAD"))
        .unwrap()
        .trim()
        .to_owned();

    // Switching back to main (matches fork point) emits no hint.
    let back_to_main = sandbox.run("base switch main");
    assert_no_overgit_hint(&back_to_main, "base switch main");

    // Switching to topic moves HEAD onto both the modified override and the add collision.
    let to_topic = sandbox.run("base switch topic");
    assert!(
        to_topic
            .stderr_text()
            .contains("overgit: upstream changed 2 owned paths; run overgit sync to merge them."),
        "{}",
        to_topic.stderr_text()
    );

    // Resetting back to the original commit emits no hint.
    let reset_back = sandbox.run(&["base", "reset", "--hard", &base_commit]);
    assert_no_overgit_hint(&reset_back, "base reset back");

    // Resetting forward onto topic emits the hint.
    let reset_forward = sandbox.run(&["base", "reset", "--hard", &topic_commit]);
    assert!(
        reset_forward
            .stderr_text()
            .contains("overgit: upstream changed 2 owned paths; run overgit sync to merge them."),
        "{}",
        reset_forward.stderr_text()
    );

    // Merging topic into main is an integration command and auto-syncs (exiting 3 on conflict/collision).
    sandbox.run("base switch main");
    sandbox.run(&["base", "reset", "--hard", &base_commit]);
    let merged = cli_code(root, "base merge --ff-only topic", 3);
    assert!(
        merged.stderr_text().contains("overgit resolve"),
        "{}",
        merged.stderr_text()
    );
    sandbox.run("sync --abort");
}

#[test]
fn base_rebase_continue_auto_syncs_after_conflict_resolution() {
    let sandbox = Sandbox::new(&[("owned", b"base\n"), ("shared", b"line 1\n")]).initialized();
    let root = &sandbox.root;
    sandbox.commit_file("owned", b"overlay\n", "overlay");

    // Create upstream branch changing `owned` first, then `shared`.
    sandbox.run("base switch -c upstream");
    sandbox.run("detach");
    write(root, "owned", b"upstream owned\n");
    commit_all(root, "upstream owned");
    write(root, "shared", b"upstream shared\n");
    commit_all(root, "upstream shared");
    sandbox.run("attach");

    // On main, edit `shared` differently so rebase stops on a conflict after applying `owned`.
    sandbox.run("base switch main");
    sandbox.run("detach");
    write(root, "shared", b"main shared\n");
    commit_all(root, "main shared");
    sandbox.run("attach");

    let conflict = cli_code(root, "base rebase upstream", 1);
    assert!(
        conflict.stderr_text().contains("remains detached"),
        "{}",
        conflict.stderr_text()
    );

    write(root, "shared", b"resolved shared\n");
    git_ok(root, "add shared");
    let finished = cli_code(root, "base -c core.editor=true rebase --continue", 3);
    assert!(
        finished.stderr_text().contains("overgit resolve"),
        "{}",
        finished.stderr_text()
    );
    assert!(!finished.stderr_text().contains("remains detached"));
    sandbox.run("sync --abort");
}

#[test]
fn readonly_base_commands_never_hint_even_when_out_of_sync() {
    let sandbox = Sandbox::new(&[("owned", b"base\n")]).initialized();
    let root = &sandbox.root;
    sandbox.commit_file("owned", b"overlay\n", "overlay");
    sandbox.upstream(&[("owned", Some(b"upstream\n"))]);

    // Confirm overlay really is out of sync.
    cli_code(root, "sync --dry-run", 4);

    for args in [
        "rev-parse HEAD",
        "hash-object owned",
        "diff",
        "status",
        "log -1",
    ] {
        let expected = git(root, args);
        let actual = cli(root, format!("base {args}").as_str());
        assert_eq!(actual.status.code(), expected.status.code(), "base {args}");
        assert_eq!(actual.stdout, expected.stdout, "base {args}");
        assert_eq!(actual.stderr, expected.stderr, "base {args}");
        assert_no_overgit_hint(&actual, args);
    }
}

#[test]
fn base_pull_stays_quiet_when_owned_file_replaces_masked_base_directory() {
    let sandbox =
        Sandbox::new(&[("rules/sub/item", b"base item\n"), ("other", b"v1\n")]).initialized();
    let writer = attach_upstream(&sandbox);
    sandbox.run("rm rules");
    write(&sandbox.root, "rules/sub", b"replacement file\n");
    sandbox.run("add rules/sub");
    sandbox.run("commit -m replace-dir-with-file");

    // Advance HEAD on an unrelated file; `rules/sub` is a tree in base HEAD.
    write(&writer, "other", b"v2\n");
    commit_all(&writer, "unrelated update");
    let output = sandbox.run("base pull");
    assert_no_overgit_hint(&output, "base pull with file replacing masked base dir");
}

#[test]
fn manual_detach_base_pull_does_not_reattach_or_hint() {
    let sandbox = Sandbox::new(&[("owned", b"base\n")]).initialized();
    let writer = attach_upstream(&sandbox);
    sandbox.commit_file("owned", b"overlay\n", "overlay");
    sandbox.run("detach");

    write(&writer, "owned", b"upstream\n");
    commit_all(&writer, "upstream change");
    let output = sandbox.run("base pull");
    assert_no_overgit_hint(&output, "manual detach base pull");
    assert!(sandbox.root.join(".overgit/local/detached.json").exists());
}

#[test]
fn failed_base_command_never_emits_sync_hint() {
    let sandbox = Sandbox::new(&[("owned", b"base\n")]).initialized();
    let root = &sandbox.root;
    sandbox.commit_file("owned", b"overlay\n", "overlay");
    sandbox.upstream(&[("owned", Some(b"upstream\n"))]);

    // Confirm overlay is out of sync.
    cli_code(root, "sync --dry-run", 4);

    let failed = cli_code(root, "base switch nonexistent-branch", 128);
    assert_no_overgit_hint(&failed, "failed base switch");
}

#[test]
fn doctor_fix_upgrades_managed_hook_with_removed_apply_command() {
    let sandbox = Sandbox::new(&[("base.txt", b"base\n")]).initialized();
    let exe = support::overgit_bin();
    let outdated_hook = format!(
        "#!/bin/sh\n# BEGIN overgit managed hook\n(\n  if [ \"${{OVERGIT_SKIP_HOOKS:-}}\" != 1 ] && overgit_hook_root=$(git rev-parse --show-toplevel 2>/dev/null && printf .); then\n    overgit_hook_root=${{overgit_hook_root%.}}\n    overgit_hook_root=${{overgit_hook_root%?}}\n    if [ -n \"$overgit_hook_root\" ] && {{ [ -e \"$overgit_hook_root/.overgit/gitdir\" ] || [ -e \"$overgit_hook_root/.overgit/.git\" ]; }}; then\n      '{exe}' -C \"$overgit_hook_root\" apply >/dev/null\n    fi\n  fi\n) </dev/null || true\n# END overgit managed hook\necho user-body\n"
    );
    sandbox.write(".git/hooks/post-checkout", outdated_hook.as_bytes());
    sandbox.chmod(".git/hooks/post-checkout", 0o755);

    let before = sandbox.cli("doctor --porcelain", 4).json();
    assert!(
        before
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["code"] == "stale-managed-hooks" && item["fixable"] == true }),
        "{before}"
    );

    let after = sandbox.run("doctor --fix --porcelain").json();
    assert!(after.as_array().unwrap().is_empty(), "{after}");

    let refreshed = std::fs::read_to_string(sandbox.root.join(".git/hooks/post-checkout")).unwrap();
    assert!(refreshed.contains("attach >/dev/null"), "{refreshed}");
    assert!(!refreshed.contains("apply >/dev/null"), "{refreshed}");
    assert!(refreshed.contains("echo user-body"), "{refreshed}");
}

#[test]
fn untrack_idempotent_add_post_subcommand_quiet_and_removed_sync_continue() {
    let sandbox = Sandbox::new(&[("config.txt", b"base\n")]).initialized();

    // `overgit restore` is removed and exits 2.
    cli_code(&sandbox.root, "restore config.txt", 2);

    // `overgit add` is idempotent without --force.
    sandbox.write("config.txt", b"v1\n");
    sandbox.run("add -q config.txt");
    sandbox.write("config.txt", b"v2\n");
    let restaged = sandbox.run("add config.txt");
    assert!(
        restaged.stdout_text().contains("owned \"config.txt\""),
        "{}",
        restaged.stdout_text()
    );
    assert_eq!(sandbox.overlay("show :config.txt"), b"v2\n");

    // `overgit commit -qm` works cleanly with quiet output.
    let commit = sandbox.run(&["commit", "-qm", "save v2"]);
    assert!(commit.stdout.is_empty(), "{}", commit.stdout_text());

    // `overgit diff --quiet` still forwards --quiet to Git (exit 1 on dirty diff, no stdout).
    sandbox.write("config.txt", b"v3\n");
    let diff = cli_code(&sandbox.root, "diff --quiet", 1);
    assert!(diff.stdout.is_empty());

    // Clean `overgit untrack` refuses dirty edits and succeeds with --force emitting "untracked".
    cli_code(&sandbox.root, "untrack config.txt", 1);
    let untracked = sandbox.run("untrack --force config.txt");
    assert!(
        untracked.stdout_text().contains("untracked \"config.txt\""),
        "{}",
        untracked.stdout_text()
    );
    sandbox.assert_file("config.txt", b"base\n");
    assert!(!sandbox.root.join(".overgit/local/backups").exists());

    // `overgit sync --continue` is removed and exits 2.
    cli_code(&sandbox.root, "sync --continue", 2);
}

#[test]
fn resolve_feedback_covers_adopt_conflict_remaining_count_and_completion() {
    let sandbox = Sandbox::new(&[("a.txt", b"base\n")]).initialized();
    sandbox.commit_file("a.txt", b"ours a\n", "a");
    sandbox.commit_file("b.txt", b"ours b\n", "b");

    sandbox.upstream(&[
        ("a.txt", Some(b"theirs a\n")),
        ("b.txt", Some(b"theirs b\n")),
    ]);

    cli_code(&sandbox.root, "sync", 3);

    // `--adopt` conflict prints explicit guidance rather than staying silent.
    let adopt = cli_code(&sandbox.root, "resolve --adopt b.txt", 3);
    assert!(
        adopt.stdout_text().contains("conflict in b.txt"),
        "{}",
        adopt.stdout_text()
    );

    // Resolving one path while another remains prints the remaining count (singular).
    let partial = cli_code(&sandbox.root, "resolve --keep a.txt", 3);
    assert!(
        partial
            .stdout_text()
            .contains("resolved a.txt (1 pending path remaining)"),
        "{}",
        partial.stdout_text()
    );

    // Resolving the final path prints sync complete and exits 0.
    sandbox.write("b.txt", b"merged b\n");
    let done = sandbox.run("resolve b.txt");
    assert!(
        done.stdout_text().contains("resolved b.txt; sync complete"),
        "{}",
        done.stdout_text()
    );
    assert!(!sandbox.root.join(".overgit/local/sync.json").exists());
}

#[test]
fn sync_force_overwrites_dirty_masked_file_without_backups() {
    let sandbox = Sandbox::new(&[("rules/old.txt", b"old\n")]).initialized();
    sandbox.run("rm rules");
    sandbox.run("commit -m opaque");

    sandbox.upstream(&[("rules/new.txt", Some(b"upstream\n"))]);
    git_ok(
        &sandbox.root,
        "update-index --no-skip-worktree rules/new.txt",
    );
    sandbox.write("rules/new.txt", b"dirty local edit\n");

    // Without --force, sync refuses to delete dirty file.
    let refused = cli_code(&sandbox.root, "sync", 1);
    assert!(
        refused.stderr_text().contains("uncommitted changes"),
        "{}",
        refused.stderr_text()
    );
    sandbox.assert_file("rules/new.txt", b"dirty local edit\n");

    // With --force, sync hides it directly with zero backups.
    sandbox.run("sync --force");
    assert!(!sandbox.root.join("rules/new.txt").exists());
    assert!(!sandbox.root.join(".overgit/local/backups").exists());
}

#[test]
fn status_is_compact_pluralized_hides_masks_without_all_and_avoids_duplicate_notices() {
    let sandbox = Sandbox::new(&[
        ("config.txt", b"base\n"),
        ("rules/item.txt", b"rule\n"),
        ("docs/SPEC.md", b"spec\n"),
    ])
    .initialized();
    sandbox.commit_file("config.txt", b"mine\n", "own");
    sandbox.run("rm rules");
    sandbox.run("rm --pattern SPEC.md");
    sandbox.run("commit -m masks");

    // Clean status is 3 lines, hides opaque/pattern entries, and uses singular "1 base worktree".
    let clean = sandbox.run("status").stdout_text().into_owned();
    let lines: Vec<_> = clean.lines().collect();
    assert_eq!(lines.len(), 3, "{clean}");
    assert!(clean.contains("3 owned paths; 1 base worktree"), "{clean}");
    assert!(!clean.contains("opaque"), "{clean}");
    assert!(!clean.contains("pattern"), "{clean}");

    // `--all` reveals opaque dirs, patterns, and unchanged files with readable labels.
    let all = sandbox.run("status --all").stdout_text().into_owned();
    assert!(all.contains("opaque   rules"), "{all}");
    assert!(all.contains("pattern  SPEC.md"), "{all}");
    assert!(all.contains("unchanged"), "{all}");
    assert!(all.contains("config.txt"), "{all}");

    // Modified file shows readable "modified" label, not cryptic ". M same".
    sandbox.write("config.txt", b"edited\n");
    let dirty = sandbox.run("status").stdout_text().into_owned();
    assert!(dirty.contains("modified"), "{dirty}");
    assert!(!dirty.contains(". M"), "{dirty}");

    // During pending sync, status shows sync notice once (never duplicated from doctor).
    sandbox.upstream(&[("config.txt", Some(b"upstream\n"))]);
    cli_code(&sandbox.root, "sync", 3);
    let pending = sandbox.run("status").stdout_text().into_owned();
    assert_eq!(pending.matches("sync in progress").count(), 1, "{pending}");
    assert!(!pending.contains("sync-in-progress"), "{pending}");
    assert!(!pending.contains("sync --continue"), "{pending}");
    sandbox.run("sync --abort");
}
