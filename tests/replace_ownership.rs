mod support;

use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};
use support::{OutputExt as _, Sandbox, cli_code, git_ok, manifest, write};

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

#[allow(
    clippy::unwrap_used,
    reason = "test helper panics on unexpected fixture error"
)]
fn delete_in_base_head(root: &Path, path: &str, remove_from_index: bool) {
    let parent = String::from_utf8(git_ok(root, "rev-parse HEAD")).unwrap();
    let index = tempfile::NamedTempFile::new().unwrap();
    let run_with_index = |args: &[&str]| {
        let mut cmd = support::command("git", root);
        cmd.env("GIT_INDEX_FILE", index.path()).args(args);
        support::checked(&mut cmd, 0)
    };
    run_with_index(&["read-tree", "HEAD"]);
    run_with_index(&["update-index", "--force-remove", "--", path]);
    let tree = String::from_utf8(run_with_index(&["write-tree"]).stdout).unwrap();
    let commit = String::from_utf8(git_ok(
        root,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            parent.trim(),
            "-m",
            "delete upstream",
        ],
    ))
    .unwrap();
    git_ok(root, &["update-ref", "HEAD", commit.trim()]);
    if remove_from_index {
        git_ok(root, &["update-index", "--force-remove", "--", path]);
    }
}

#[test]
fn add_replace_records_replace_without_base_snapshot_and_handles_untracked() {
    let sandbox = Sandbox::new(&[
        ("tracked.txt", b"secret base content\n"),
        ("mix/tracked.txt", b"mix base\n"),
    ])
    .initialized();

    sandbox.write("tracked.txt", b"mine\n");
    sandbox.write("untracked.txt", b"added\n");
    sandbox.write("mix/tracked.txt", b"mix mine\n");
    sandbox.write("mix/untracked.txt", b"mix added\n");

    sandbox.run("add --replace tracked.txt untracked.txt mix");
    sandbox.run("commit -m replace");

    let mf = manifest(&sandbox.root);
    assert_eq!(mf["version"], 2);
    assert_eq!(mf["entries"]["tracked.txt"]["kind"], "replace");
    assert!(mf["entries"]["tracked.txt"]["base"].is_null());
    assert_eq!(mf["entries"]["untracked.txt"]["kind"], "add");
    assert!(mf["entries"]["untracked.txt"]["base"].is_null());
    assert_eq!(mf["entries"]["mix/tracked.txt"]["kind"], "replace");
    assert!(mf["entries"]["mix/tracked.txt"]["base"].is_null());
    assert_eq!(mf["entries"]["mix/untracked.txt"]["kind"], "add");
    assert!(mf["entries"]["mix/untracked.txt"]["base"].is_null());

    // Confirm no base snapshot bytes exist in manifest.json.
    let raw_manifest = String::from_utf8(sandbox.read(".overgit/manifest.json")).unwrap();
    assert!(!raw_manifest.contains("c2VjcmV0IGJhc2UgY29udGVudAo="));

    let list_human = sandbox.run("list").stdout_text().into_owned();
    assert!(list_human.contains("replace"), "{list_human}");
    assert!(list_human.contains("tracked.txt"), "{list_human}");

    let list_porcelain = sandbox.run("list --kind replace --porcelain");
    assert_eq!(
        list_porcelain.stdout_text(),
        "replace\tmix/tracked.txt\0replace\ttracked.txt\0"
    );

    let which = sandbox.run("which tracked.txt");
    assert!(
        which.stdout_text().contains("overlay replace"),
        "{}",
        which.stdout_text()
    );
    let which_porcelain = sandbox.run("which --porcelain tracked.txt");
    assert_eq!(
        which_porcelain.stdout_text(),
        "overlay\treplace\ttracked.txt\0"
    );

    let status_all = sandbox.run("status --all").stdout_text().into_owned();
    assert!(status_all.contains("replace"), "{status_all}");
    assert!(status_all.contains("tracked.txt"), "{status_all}");

    let status_json = sandbox.run("status --porcelain").json();
    let row = support::row(
        &status_json["files"],
        &serde_json::json!({"path": "tracked.txt"}),
    )
    .unwrap();
    assert_eq!(row["kind"], "replace");
    assert_eq!(row["upstream"], "same");

    sandbox.clean_base();
}

#[test]
fn force_switching_and_preserving_replace_across_override_whiteout_and_opaque_dir() {
    let sandbox = Sandbox::new(&[
        ("ov.txt", b"ov base\n"),
        ("wo.txt", b"wo base\n"),
        ("rules/tracked.txt", b"rule base\n"),
        ("rules/hidden.txt", b"hidden base\n"),
    ])
    .initialized();

    // Start as override.
    sandbox.commit_file("ov.txt", b"ov overlay\n", "override");
    assert_eq!(
        manifest(&sandbox.root)["entries"]["ov.txt"]["kind"],
        "override"
    );

    // Without --force, add --replace skips and hints to switch with --force.
    let skipped = sandbox
        .run("add --replace ov.txt")
        .stdout_text()
        .into_owned();
    assert!(
        skipped.contains("already owned") && skipped.contains("replace"),
        "{skipped}"
    );
    assert_eq!(
        manifest(&sandbox.root)["entries"]["ov.txt"]["kind"],
        "override"
    );

    // With --force --replace, switch override -> replace and drop base bytes.
    sandbox.run("add --replace --force ov.txt");
    let mf = manifest(&sandbox.root);
    assert_eq!(mf["entries"]["ov.txt"]["kind"], "replace");
    assert!(mf["entries"]["ov.txt"]["base"].is_null());

    // add --force WITHOUT --replace preserves replace mode.
    sandbox.write("ov.txt", b"ov overlay v2\n");
    sandbox.run("add --force ov.txt");
    let mf = manifest(&sandbox.root);
    assert_eq!(mf["entries"]["ov.txt"]["kind"], "replace");
    assert!(mf["entries"]["ov.txt"]["base"].is_null());

    // Single-file whiteout -> recreate -> add --replace --force -> replace.
    sandbox.run("rm wo.txt");
    sandbox.write("wo.txt", b"wo replaced\n");
    sandbox.run("add --replace --force wo.txt");
    let mf = manifest(&sandbox.root);
    assert_eq!(mf["entries"]["wo.txt"]["kind"], "replace");
    assert!(mf["entries"]["wo.txt"]["base"].is_null());

    // Opaque directory -> add --replace on a tracked path inside it.
    sandbox.run("rm rules");
    sandbox.write("rules/tracked.txt", b"my rule\n");
    sandbox.run("add --replace rules/tracked.txt");
    sandbox.run("commit -m rules");
    let mf = manifest(&sandbox.root);
    assert_eq!(mf["entries"]["rules/tracked.txt"]["kind"], "replace");
    assert!(mf["entries"]["rules/tracked.txt"]["base"].is_null());
    sandbox.assert_paths(&["rules/tracked.txt"], &["rules/hidden.txt"]);

    // Upstream edits both files under rules/; replace stays untouched and hidden stays hidden.
    sandbox.upstream(&[
        ("rules/tracked.txt", Some(b"upstream rule\n")),
        ("rules/hidden.txt", Some(b"upstream hidden\n")),
    ]);
    sandbox.run("sync");
    sandbox.assert_file("rules/tracked.txt", b"my rule\n");
    sandbox.assert_paths(&["rules/tracked.txt"], &["rules/hidden.txt"]);
    sandbox.clean_base();
}

#[test]
fn sync_ignores_upstream_text_binary_and_symlink_edits_for_replace() {
    let sandbox = Sandbox::new(&[
        ("text.txt", b"base text\n"),
        ("bin.dat", b"\x00\x01\x02\x03"),
        ("mode.sh", b"#!/bin/sh\necho base\n"),
    ])
    .initialized();

    sandbox.write("text.txt", b"my text\n");
    sandbox.write("bin.dat", b"\x00\xff\xfe\xfd");
    sandbox.write("mode.sh", b"#!/bin/sh\necho mine\n");
    sandbox.chmod("mode.sh", 0o755);
    sandbox.run("add --replace text.txt bin.dat mode.sh");
    sandbox.run(&["commit", "-m", "replace all"]);

    // Upstream edits text, binary, and replaces mode.sh with a symlink.
    sandbox.run("detach");
    sandbox.write("text.txt", b"upstream text changed\n");
    sandbox.write("bin.dat", b"\x00\x10\x20\x30\x40");
    fs::remove_file(sandbox.root.join("mode.sh")).unwrap();
    symlink("text.txt", sandbox.root.join("mode.sh")).unwrap();
    git_ok(&sandbox.root, "add --all");
    git_ok(&sandbox.root, &["commit", "-m", "upstream edits"]);
    sandbox.run("attach");

    // Dry-run and sync both exit 0 with no conflicts.
    let dry = sandbox.run("sync --dry-run");
    assert!(dry.stdout_text().is_empty(), "{}", dry.stdout_text());

    let sync_out = sandbox.run("sync");
    assert!(
        sync_out.stdout_text().contains("already up to date"),
        "{}",
        sync_out.stdout_text()
    );

    sandbox.assert_file("text.txt", b"my text\n");
    sandbox.assert_file("bin.dat", b"\x00\xff\xfe\xfd");
    sandbox.assert_file("mode.sh", b"#!/bin/sh\necho mine\n");
    assert_ne!(sandbox.mode("mode.sh") & 0o111, 0);
    sandbox.clean_base();
}

#[test]
fn sync_transitions_upstream_deleted_replace_to_add_cleanly() {
    let sandbox = Sandbox::new(&[("gone.txt", b"base gone\n")]).initialized();

    sandbox.write("gone.txt", b"my kept content\n");
    sandbox.run("add --replace gone.txt");
    sandbox.run(&["commit", "-m", "replace gone"]);

    sandbox.upstream(&[("gone.txt", None)]);

    // Base stays clean via .git/info/exclude and doctor reports no warnings.
    sandbox.clean_base();
    let exclude = String::from_utf8(sandbox.read(".git/info/exclude")).unwrap();
    assert!(exclude.contains("/gone.txt"), "{exclude}");
    sandbox.run("doctor");

    // Status reports deleted until sync transitions it to add.
    let status = sandbox.run("status --porcelain").json();
    let row = support::row(&status["files"], &serde_json::json!({"path": "gone.txt"})).unwrap();
    assert_eq!(row["kind"], "replace");
    assert_eq!(row["upstream"], "deleted");

    // Dry-run reports sync needed (exit 4).
    sandbox.cli("sync --dry-run", 4);

    // Sync transitions replace -> add without prompting or conflicts.
    sandbox.run("sync");
    let mf = manifest(&sandbox.root);
    assert_eq!(mf["entries"]["gone.txt"]["kind"], "add");
    assert!(mf["entries"]["gone.txt"]["base"].is_null());
    sandbox.assert_file("gone.txt", b"my kept content\n");
    sandbox.clean_base();
}

#[test]
fn resolve_replace_handles_conflict_binary_collision_deleted_whiteout_and_abort() {
    // 1. Text conflict + subsequent upstream edit.
    let sandbox = Sandbox::new(&[("text.txt", b"line 1\nline 2\n")]).initialized();
    sandbox.commit_file("text.txt", b"overlay 1\nline 2\n", "override");
    sandbox.upstream(&[("text.txt", Some(b"upstream 1\nline 2\n"))]);

    sandbox.cli("sync", 3);
    let markers = String::from_utf8(sandbox.read("text.txt")).unwrap();
    assert!(markers.contains("<<<<<<<"), "{markers}");

    sandbox.run("resolve --replace text.txt");
    sandbox.assert_file("text.txt", b"overlay 1\nline 2\n");
    let mf = manifest(&sandbox.root);
    assert_eq!(mf["entries"]["text.txt"]["kind"], "replace");
    assert!(mf["entries"]["text.txt"]["base"].is_null());

    // Subsequent upstream edit does not conflict or warn in doctor.
    let writer = attach_upstream(&sandbox);
    write(&writer, "text.txt", b"upstream 2\nline 2\n");
    commit_all(&writer, "upstream 2");
    git_ok(&sandbox.root, "fetch origin");
    sandbox.run("doctor");
    sandbox.run("base pull");
    sandbox.run("sync");
    sandbox.assert_file("text.txt", b"overlay 1\nline 2\n");

    // 2. Binary conflict -> resolve --replace.
    let bin_sb = Sandbox::new(&[("blob.bin", b"\x00\x01\x02")]).initialized();
    bin_sb.commit_file("blob.bin", b"\x00\xaa\xbb", "bin override");
    bin_sb.upstream(&[("blob.bin", Some(b"\x00\xcc\xdd"))]);
    bin_sb.cli("sync", 3);
    bin_sb.run("resolve --replace blob.bin");
    bin_sb.assert_file("blob.bin", b"\x00\xaa\xbb");
    assert_eq!(
        manifest(&bin_sb.root)["entries"]["blob.bin"]["kind"],
        "replace"
    );
    assert!(manifest(&bin_sb.root)["entries"]["blob.bin"]["base"].is_null());

    // 3. Addition collision -> resolve --replace.
    let col_sb = Sandbox::new(&[("other.txt", b"base\n")]).initialized();
    col_sb.commit_file("added.txt", b"my addition\n", "add");
    col_sb.upstream(&[("added.txt", Some(b"upstream addition\n"))]);
    col_sb.cli("sync", 3);
    col_sb.run("resolve --replace added.txt");
    col_sb.assert_file("added.txt", b"my addition\n");
    assert_eq!(
        manifest(&col_sb.root)["entries"]["added.txt"]["kind"],
        "replace"
    );
    assert!(manifest(&col_sb.root)["entries"]["added.txt"]["base"].is_null());
    let col_exclude = String::from_utf8(col_sb.read(".git/info/exclude")).unwrap();
    assert!(!col_exclude.contains("/added.txt"), "{col_exclude}");
    let col_flags = String::from_utf8(col_sb.git("ls-files -v -- added.txt")).unwrap();
    assert!(col_flags.starts_with('S'), "{col_flags}");
    col_sb.upstream(&[("added.txt", Some(b"upstream addition 2\n"))]);
    col_sb.run("sync");
    col_sb.assert_file("added.txt", b"my addition\n");

    // 4. Upstream deletion -> resolve --replace transitions to add.
    let del_sb = Sandbox::new(&[("gone.txt", b"base\n")]).initialized();
    del_sb.commit_file("gone.txt", b"my override\n", "override");
    del_sb.upstream(&[("gone.txt", None)]);
    del_sb.cli("sync", 3);
    del_sb.run("resolve --replace gone.txt");
    del_sb.assert_file("gone.txt", b"my override\n");
    assert_eq!(manifest(&del_sb.root)["entries"]["gone.txt"]["kind"], "add");
    assert!(manifest(&del_sb.root)["entries"]["gone.txt"]["base"].is_null());

    // 5. Rejected on whiteout.
    let wo_sb = Sandbox::new(&[("hide.txt", b"base\n")]).initialized();
    wo_sb.run("rm hide.txt");
    wo_sb.run("commit -m whiteout");
    wo_sb.upstream(&[("hide.txt", Some(b"upstream hide\n"))]);
    wo_sb.reject("resolve --replace hide.txt");

    // 6. sync --abort after resolving one path with --replace rolls back to override.
    let ab_sb = Sandbox::new(&[("a.txt", b"a base\n"), ("b.txt", b"b base\n")]).initialized();
    ab_sb.write("a.txt", b"a ours\n");
    ab_sb.write("b.txt", b"b ours\n");
    ab_sb.run("add a.txt b.txt");
    ab_sb.run("commit -m overrides");
    ab_sb.upstream(&[
        ("a.txt", Some(b"a theirs\n")),
        ("b.txt", Some(b"b theirs\n")),
    ]);
    ab_sb.cli("sync", 3);
    ab_sb.cli("resolve --replace a.txt", 3);
    assert_eq!(manifest(&ab_sb.root)["entries"]["a.txt"]["kind"], "replace");
    ab_sb.run("sync --abort");
    let mf = manifest(&ab_sb.root);
    assert_eq!(mf["entries"]["a.txt"]["kind"], "override");
    assert!(mf["entries"]["a.txt"]["base"].is_object());
    ab_sb.assert_file("a.txt", b"a ours\n");
    ab_sb.assert_file("b.txt", b"b ours\n");
}

#[test]
fn doctor_status_and_base_pull_exclude_replace_entries() {
    let sandbox = Sandbox::new(&[
        ("rep.txt", b"rep base\n"),
        ("ov.txt", b"ov base\n"),
        ("other.txt", b"other base\n"),
        ("rules/masked.txt", b"masked base\n"),
        ("docs/SPEC.md", b"spec base\n"),
    ])
    .initialized();
    let writer = attach_upstream(&sandbox);

    sandbox.write("rep.txt", b"rep mine\n");
    sandbox.run("add --replace rep.txt");
    sandbox.write("ov.txt", b"ov mine\n");
    sandbox.run("add ov.txt");
    sandbox.run("rm --pattern SPEC.md");
    sandbox.write("docs/SPEC.md", b"my spec\n");
    sandbox.run("add --replace docs/SPEC.md");
    sandbox.run("rm rules");
    sandbox.write("rules/masked.txt", b"masked mine\n");
    sandbox.run("add --replace rules/masked.txt");
    sandbox.run("commit -m setup");

    // Upstream modifies ONLY replace entries (including ones under opaque dir and pattern mask).
    write(&writer, "rep.txt", b"rep upstream 1\n");
    write(&writer, "rules/masked.txt", b"masked upstream 1\n");
    write(&writer, "docs/SPEC.md", b"spec upstream 1\n");
    commit_all(&writer, "upstream rep only");
    git_ok(&sandbox.root, "fetch origin");

    // Doctor exits 0 with no base-pull-owned warning.
    let doc = sandbox.run("doctor --porcelain").json();
    assert!(
        support::row(&doc, &serde_json::json!({"code": "base-pull-owned"})).is_none(),
        "{doc}"
    );
    let status = sandbox.run("status --porcelain").json();
    assert!(
        status["pull_blocked"].as_array().unwrap().is_empty(),
        "{status}"
    );

    // base pull prints no sync hint when only replace changed.
    let pull_rep = sandbox.run("base pull");
    assert!(
        !pull_rep.stderr_text().contains("overgit: upstream changed"),
        "{}",
        pull_rep.stderr_text()
    );
    sandbox.assert_file("rep.txt", b"rep mine\n");
    sandbox.assert_file("rules/masked.txt", b"masked mine\n");
    sandbox.assert_file("docs/SPEC.md", b"my spec\n");

    // Upstream modifies BOTH rep.txt and ov.txt -> hint counts only ov.txt (1 owned path).
    write(&writer, "rep.txt", b"rep upstream 2\n");
    write(&writer, "ov.txt", b"ov upstream 1\n");
    commit_all(&writer, "upstream both");
    let pull_both = sandbox.run("base pull");
    assert!(
        pull_both
            .stderr_text()
            .contains("overgit: upstream changed 1 owned path; run overgit sync to merge it."),
        "{}",
        pull_both.stderr_text()
    );
    sandbox.assert_file("rep.txt", b"rep mine\n");
}

#[test]
fn data_safety_detach_restore_recovery_pull_and_manifest_validation() {
    let sandbox = Sandbox::new(&[("rep.txt", b"base v1\n")]).initialized();
    let remote = sandbox.bare_remote("overlay.git");
    sandbox.overlay(&["remote", "add", "origin", remote.to_str().unwrap()]);

    sandbox.write("rep.txt", b"replace v1\n");
    sandbox.run("add --replace rep.txt");
    sandbox.run(&["commit", "-m", "replace v1"]);
    sandbox.overlay("push -u origin main");

    // detach restores pristine base and preserves overlay; attach remounts replace.
    sandbox.write("rep.txt", b"replace v1 dirty\n");
    sandbox.run("detach");
    sandbox.assert_file("rep.txt", b"base v1\n");
    sandbox.run("attach");
    sandbox.assert_file("rep.txt", b"replace v1 dirty\n");
    sandbox.clean_base();

    // restore --force backs up uncommitted edits and returns file to base.
    sandbox.run("restore --force rep.txt");
    sandbox.assert_file("rep.txt", b"base v1\n");
    assert!(
        !manifest(&sandbox.root)["entries"]
            .as_object()
            .unwrap()
            .contains_key("rep.txt")
    );
    let flags = String::from_utf8(sandbox.git("ls-files -v -- rep.txt")).unwrap();
    assert!(!flags.starts_with('S'), "{flags}");
    sandbox.assert_backups(&[b"replace v1 dirty\n"]);

    // Clone into a second checkout and pull a new replace entry cleanly.
    let other = sandbox.clone_overlay(&remote);
    assert_eq!(manifest(&other)["entries"]["rep.txt"]["kind"], "replace");
    assert!(manifest(&other)["entries"]["rep.txt"]["base"].is_null());
    support::assert_file(&other, "rep.txt", b"replace v1\n");
    let other_flags = String::from_utf8(git_ok(&other, "ls-files -v -- rep.txt")).unwrap();
    assert!(other_flags.starts_with('S'), "{other_flags}");

    // Pull a new replace entry from a second overlay checkout/remote cleanly.
    let pull_sb = Sandbox::new(&[("p.txt", b"p base\n"), ("q.txt", b"q base\n")]).initialized();
    let pull_remote = pull_sb.bare_remote("pull-overlay.git");
    pull_sb.overlay(&["remote", "add", "origin", pull_remote.to_str().unwrap()]);
    pull_sb.commit_file("p.txt", b"p ov\n", "init");
    pull_sb.overlay("push -u origin main");
    let pull_other = pull_sb.clone_overlay(&pull_remote);
    pull_sb.write("q.txt", b"q replace\n");
    pull_sb.run("add --replace q.txt");
    pull_sb.run(&["commit", "-m", "add q replace"]);
    pull_sb.overlay("push origin main");
    cli_code(&pull_other, "pull", 0);
    assert_eq!(manifest(&pull_other)["entries"]["q.txt"]["kind"], "replace");
    assert!(manifest(&pull_other)["entries"]["q.txt"]["base"].is_null());
    support::assert_file(&pull_other, "q.txt", b"q replace\n");
    let q_flags = String::from_utf8(git_ok(&pull_other, "ls-files -v -- q.txt")).unwrap();
    assert!(q_flags.starts_with('S'), "{q_flags}");

    // rm on a replace entry creates a valid whiteout carrying the current base snapshot.
    pull_sb.run("rm q.txt");
    let q_entry = &manifest(&pull_sb.root)["entries"]["q.txt"];
    assert_eq!(q_entry["kind"], "delete");
    assert!(q_entry["base"].is_object());
    pull_sb.run("doctor");

    // recovery restore works onto a replace path.
    let list = sandbox.run("recovery list --porcelain").json();
    let backup_id = list["entries"][0]["id"].as_str().unwrap().to_owned();
    cli_code(&sandbox.root, &["add", "--replace", "rep.txt"], 0);
    sandbox.run(&["commit", "-m", "re-add replace"]);
    sandbox.run(&["recovery", "restore", &backup_id]);
    sandbox.assert_file("rep.txt", b"replace v1 dirty\n");

    // Corrupted manifest with kind: "replace" and non-null base is rejected by doctor.
    let mut bad = manifest(&sandbox.root);
    bad["entries"]["rep.txt"]["base"] = serde_json::json!({
        "mode": "100644",
        "data": "YmFzZSB2MQo="
    });
    sandbox.write(
        ".overgit/manifest.json",
        serde_json::to_string_pretty(&bad).unwrap().as_bytes(),
    );
    let doc = sandbox.cli("doctor --porcelain", 4).json();
    assert!(
        support::row(&doc, &serde_json::json!({"code": "manifest-invalid"})).is_some(),
        "{doc}"
    );
}

#[test]
fn base_pull_deletion_of_replace_hints_excludes_and_syncs_to_add() {
    let sandbox = Sandbox::new(&[("rep.txt", b"rep base\n")]).initialized();
    let writer = attach_upstream(&sandbox);

    sandbox.write("rep.txt", b"rep kept\n");
    sandbox.run("add --replace rep.txt");
    sandbox.run(&["commit", "-m", "replace rep"]);

    fs::remove_file(writer.join("rep.txt")).unwrap();
    commit_all(&writer, "delete rep upstream");

    let pull = sandbox.run("base pull");
    assert!(
        pull.stderr_text()
            .contains("overgit: upstream changed 1 owned path; run overgit sync to merge it."),
        "{}",
        pull.stderr_text()
    );
    sandbox.assert_file("rep.txt", b"rep kept\n");
    let exclude = String::from_utf8(sandbox.read(".git/info/exclude")).unwrap();
    assert!(exclude.contains("/rep.txt"), "{exclude}");
    sandbox.clean_base();
    let doc = sandbox.run("doctor --porcelain").json();
    assert!(
        doc.as_array().unwrap().is_empty(),
        "expected no doctor warnings: {doc}"
    );

    sandbox.run("sync");
    let mf = manifest(&sandbox.root);
    assert_eq!(mf["entries"]["rep.txt"]["kind"], "add");
    assert!(mf["entries"]["rep.txt"]["base"].is_null());
    sandbox.assert_file("rep.txt", b"rep kept\n");
    sandbox.clean_base();
}

#[test]
fn resolve_replace_without_active_sync_handles_conflict_collision_and_deleted() {
    // Conflict without sync.json.
    let conflict_sb = Sandbox::new(&[("text.txt", b"line 1\nline 2\n")]).initialized();
    conflict_sb.commit_file("text.txt", b"overlay 1\nline 2\n", "override");
    conflict_sb.upstream(&[("text.txt", Some(b"upstream 1\nline 2\n"))]);
    assert!(!conflict_sb.root.join(".overgit/local/sync.json").exists());
    conflict_sb.run("resolve --replace text.txt");
    assert!(!conflict_sb.root.join(".overgit/local/sync.json").exists());
    conflict_sb.assert_file("text.txt", b"overlay 1\nline 2\n");
    let mf = manifest(&conflict_sb.root);
    assert_eq!(mf["entries"]["text.txt"]["kind"], "replace");
    assert!(mf["entries"]["text.txt"]["base"].is_null());

    // Collision without sync.json also removes stale exclude and sets skip-worktree.
    let col_sb = Sandbox::new(&[("other.txt", b"base\n")]).initialized();
    col_sb.commit_file("added.txt", b"my addition\n", "add");
    col_sb.upstream(&[("added.txt", Some(b"upstream addition\n"))]);
    assert!(!col_sb.root.join(".overgit/local/sync.json").exists());
    let before_exclude = String::from_utf8(col_sb.read(".git/info/exclude")).unwrap();
    assert!(before_exclude.contains("/added.txt"), "{before_exclude}");
    col_sb.run("resolve --replace added.txt");
    assert!(!col_sb.root.join(".overgit/local/sync.json").exists());
    col_sb.assert_file("added.txt", b"my addition\n");
    let mf = manifest(&col_sb.root);
    assert_eq!(mf["entries"]["added.txt"]["kind"], "replace");
    assert!(mf["entries"]["added.txt"]["base"].is_null());
    let after_exclude = String::from_utf8(col_sb.read(".git/info/exclude")).unwrap();
    assert!(!after_exclude.contains("/added.txt"), "{after_exclude}");
    let flags = String::from_utf8(col_sb.git("ls-files -v -- added.txt")).unwrap();
    assert!(flags.starts_with('S'), "{flags}");

    // Deleted without sync.json transitions override -> add.
    let del_sb = Sandbox::new(&[("gone.txt", b"base\n")]).initialized();
    del_sb.commit_file("gone.txt", b"my override\n", "override");
    del_sb.upstream(&[("gone.txt", None)]);
    assert!(!del_sb.root.join(".overgit/local/sync.json").exists());
    del_sb.run("resolve --replace gone.txt");
    assert!(!del_sb.root.join(".overgit/local/sync.json").exists());
    del_sb.assert_file("gone.txt", b"my override\n");
    let mf = manifest(&del_sb.root);
    assert_eq!(mf["entries"]["gone.txt"]["kind"], "add");
    assert!(mf["entries"]["gone.txt"]["base"].is_null());
}

#[test]
fn upstream_deleted_replace_preserves_edits_and_supports_rm_and_restore() {
    // 1. sync preserves uncommitted overlay edits when transitioning replace -> add.
    let sync_sb = Sandbox::new(&[("rep.txt", b"base\n")]).initialized();
    sync_sb.write("rep.txt", b"v1\n");
    sync_sb.run("add --replace rep.txt");
    sync_sb.run(&["commit", "-m", "replace rep"]);
    sync_sb.write("rep.txt", b"v1 uncommitted\n");
    sync_sb.upstream(&[("rep.txt", None)]);
    sync_sb.run("sync");
    let mf = manifest(&sync_sb.root);
    assert_eq!(mf["entries"]["rep.txt"]["kind"], "add");
    assert!(mf["entries"]["rep.txt"]["base"].is_null());
    sync_sb.assert_file("rep.txt", b"v1 uncommitted\n");
    sync_sb.clean_base();

    // 2. rm on an upstream-deleted replace file before sync.
    let rm_sb = Sandbox::new(&[("del.txt", b"base\n")]).initialized();
    rm_sb.write("del.txt", b"replace del\n");
    rm_sb.run("add --replace del.txt");
    rm_sb.run(&["commit", "-m", "replace del"]);
    rm_sb.upstream(&[("del.txt", None)]);
    rm_sb.run("rm del.txt");
    assert!(!rm_sb.root.join("del.txt").exists());
    assert!(
        !manifest(&rm_sb.root)["entries"]
            .as_object()
            .unwrap()
            .contains_key("del.txt")
    );
    rm_sb.clean_base();
    rm_sb.run("doctor");
    rm_sb.run("sync");

    // 3. restore --force on an upstream-deleted replace file before sync.
    let res_sb = Sandbox::new(&[("res.txt", b"base\n")]).initialized();
    res_sb.write("res.txt", b"replace res\n");
    res_sb.run("add --replace res.txt");
    res_sb.run(&["commit", "-m", "replace res"]);
    res_sb.write("res.txt", b"dirty res\n");
    res_sb.upstream(&[("res.txt", None)]);
    res_sb.run("restore --force res.txt");
    assert!(!res_sb.root.join("res.txt").exists());
    assert!(
        !manifest(&res_sb.root)["entries"]
            .as_object()
            .unwrap()
            .contains_key("res.txt")
    );
    res_sb.assert_backups(&[b"dirty res\n"]);
    res_sb.clean_base();
    res_sb.run("doctor");
    res_sb.run("sync");
}

#[test]
fn newline_path_replace_rejected_on_pull_sync_and_resolve_without_mutating_state() {
    // 1. pull preflight rejects incoming replace entry containing '\n' when absent from local base.
    let pull_sb =
        Sandbox::new(&[("keep.txt", b"keep\n"), ("tracked\nname", b"base\n")]).initialized();
    let remote = pull_sb.bare_remote("overlay.git");
    pull_sb.overlay(&["remote", "add", "origin", remote.to_str().unwrap()]);
    pull_sb.commit_file("keep.txt", b"keep ov\n", "init");
    pull_sb.overlay("push -u origin main");

    let other = pull_sb.clone_overlay(&remote);
    cli_code(&other, "detach", 0);
    git_ok(&other, &["rm", "--", "tracked\nname"]);
    git_ok(&other, &["commit", "-m", "remove newline file"]);
    cli_code(&other, "attach", 0);

    pull_sb.write("tracked\nname", b"mine\n");
    pull_sb.run(&["add", "--replace", "tracked\nname"]);
    pull_sb.run(&["commit", "-m", "replace newline"]);
    pull_sb.overlay("push origin main");

    let other_manifest_before = fs::read(other.join(".overgit/manifest.json")).unwrap();
    let pull_out = cli_code(&other, "pull", 1);
    assert!(
        pull_out
            .stderr_text()
            .contains("cannot be represented in Git exclude"),
        "{}",
        pull_out.stderr_text()
    );
    assert_eq!(
        fs::read(other.join(".overgit/manifest.json")).unwrap(),
        other_manifest_before
    );
    assert!(!other.join(".overgit/local/sync.json").exists());

    // 2. sync rejects upstream-deleted replace path containing '\n' before mutating state.
    let sync_sb = Sandbox::new(&[("tracked\nname", b"base\n")]).initialized();
    sync_sb.write("tracked\nname", b"mine\n");
    sync_sb.run(&["add", "--replace", "tracked\nname"]);
    sync_sb.run(&["commit", "-m", "replace newline"]);
    delete_in_base_head(&sync_sb.root, "tracked\nname", true);
    let sync_manifest_before = sync_sb.read(".overgit/manifest.json");
    let sync_out = sync_sb.cli("sync", 1);
    assert!(
        sync_out
            .stderr_text()
            .contains("cannot be represented in Git exclude"),
        "{}",
        sync_out.stderr_text()
    );
    assert_eq!(sync_sb.read(".overgit/manifest.json"), sync_manifest_before);
    assert!(!sync_sb.root.join(".overgit/local/sync.json").exists());
    sync_sb.assert_file("tracked\nname", b"mine\n");

    // 3. resolve --replace rejects upstream-deleted override path containing '\n'
    //    both without and with an active sync.json.
    let res_sb = Sandbox::new(&[("tracked\nname", b"base\n")]).initialized();
    res_sb.write("tracked\nname", b"ov\n");
    res_sb.run(&["add", "tracked\nname"]);
    res_sb.run(&["commit", "-m", "override newline"]);
    delete_in_base_head(&res_sb.root, "tracked\nname", true);
    let res_manifest_before = res_sb.read(".overgit/manifest.json");
    let res_out = res_sb.cli(&["resolve", "--replace", "tracked\nname"], 1);
    assert!(
        res_out
            .stderr_text()
            .contains("cannot be represented in Git exclude"),
        "{}",
        res_out.stderr_text()
    );
    assert_eq!(res_sb.read(".overgit/manifest.json"), res_manifest_before);
    assert!(!res_sb.root.join(".overgit/local/sync.json").exists());
    res_sb.assert_file("tracked\nname", b"ov\n");

    // Also with an active sync.json.
    let active_sb = Sandbox::new(&[("tracked\nname", b"base\n")]).initialized();
    active_sb.write("tracked\nname", b"ov\n");
    active_sb.run(&["add", "tracked\nname"]);
    active_sb.run(&["commit", "-m", "override newline"]);
    delete_in_base_head(&active_sb.root, "tracked\nname", false);
    active_sb.cli("sync", 3);
    git_ok(
        &active_sb.root,
        &["update-index", "--force-remove", "--", "tracked\nname"],
    );
    let active_manifest_before = active_sb.read(".overgit/manifest.json");
    let active_sync_before = active_sb.read(".overgit/local/sync.json");
    let res_active_out = active_sb.cli(&["resolve", "--replace", "tracked\nname"], 1);
    assert!(
        res_active_out
            .stderr_text()
            .contains("cannot be represented in Git exclude"),
        "{}",
        res_active_out.stderr_text()
    );
    assert_eq!(
        active_sb.read(".overgit/manifest.json"),
        active_manifest_before
    );
    assert_eq!(
        active_sb.read(".overgit/local/sync.json"),
        active_sync_before
    );
}

#[test]
fn add_auto_replaces_over_whiteout_and_override_opts_into_merge() {
    // 1. Single-file whiteout -> plain add (no --force, no --replace) -> replace.
    let wo_rep = Sandbox::new(&[("wo.txt", b"line 1\nline 2\n")]).initialized();
    let wo_writer = attach_upstream(&wo_rep);
    wo_rep.run("rm wo.txt");
    wo_rep.write("wo.txt", b"mine\n");
    wo_rep.run("add wo.txt");
    wo_rep.run(&["commit", "-m", "auto replace whiteout"]);
    let mf = manifest(&wo_rep.root);
    assert_eq!(mf["entries"]["wo.txt"]["kind"], "replace");
    assert!(mf["entries"]["wo.txt"]["base"].is_null());

    // Upstream edits do not warn in doctor or conflict on sync.
    write(&wo_writer, "wo.txt", b"upstream 1\nupstream 2\n");
    commit_all(&wo_writer, "upstream edit wo");
    git_ok(&wo_rep.root, "fetch origin");
    let doc = wo_rep.run("doctor --porcelain").json();
    assert!(
        support::row(&doc, &serde_json::json!({"code": "base-pull-owned"})).is_none(),
        "{doc}"
    );
    wo_rep.run("base pull");
    wo_rep.run("sync");
    wo_rep.assert_file("wo.txt", b"mine\n");
    wo_rep.clean_base();

    // 2. Single-file whiteout -> add --override (no --force) -> override with three-way merge.
    let wo_ov = Sandbox::new(&[("wo.txt", b"line 1\nline 2\nline 3\n")]).initialized();
    wo_ov.run("rm wo.txt");
    wo_ov.write("wo.txt", b"mine 1\nline 2\nline 3\n");
    wo_ov.run("add --override wo.txt");
    wo_ov.run(&["commit", "-m", "override whiteout"]);
    let mf = manifest(&wo_ov.root);
    assert_eq!(mf["entries"]["wo.txt"]["kind"], "override");
    assert!(mf["entries"]["wo.txt"]["base"].is_object());
    wo_ov.upstream(&[("wo.txt", Some(b"line 1\nline 2\nupstream 3\n"))]);
    wo_ov.run("sync");
    wo_ov.assert_file("wo.txt", b"mine 1\nline 2\nupstream 3\n");
    wo_ov.clean_base();
}

#[test]
fn add_auto_replaces_over_opaque_dir_and_pattern_while_override_opts_into_merge() {
    // 1. Opaque directory -> plain add dir -> replace; add --override file -> override.
    let dir_sb = Sandbox::new(&[
        ("rules/auto.txt", b"a1\na2\na3\n"),
        ("rules/merged.txt", b"m1\nm2\nm3\n"),
        ("rules/hidden.txt", b"hidden\n"),
    ])
    .initialized();
    dir_sb.run("rm rules");
    dir_sb.write("rules/auto.txt", b"auto mine\n");
    dir_sb.run("add rules");
    dir_sb.write("rules/merged.txt", b"merged mine 1\nm2\nm3\n");
    dir_sb.run("add --override rules/merged.txt");
    dir_sb.run(&["commit", "-m", "opaque mixed"]);
    let mf = manifest(&dir_sb.root);
    assert_eq!(mf["entries"]["rules/auto.txt"]["kind"], "replace");
    assert!(mf["entries"]["rules/auto.txt"]["base"].is_null());
    assert_eq!(mf["entries"]["rules/merged.txt"]["kind"], "override");
    assert!(mf["entries"]["rules/merged.txt"]["base"].is_object());
    dir_sb.assert_paths(
        &["rules/auto.txt", "rules/merged.txt"],
        &["rules/hidden.txt"],
    );
    dir_sb.upstream(&[
        ("rules/auto.txt", Some(b"auto upstream\n")),
        ("rules/merged.txt", Some(b"m1\nm2\nmerged upstream 3\n")),
        ("rules/hidden.txt", Some(b"hidden upstream\n")),
    ]);
    dir_sb.run("sync");
    dir_sb.assert_file("rules/auto.txt", b"auto mine\n");
    dir_sb.assert_file(
        "rules/merged.txt",
        b"merged mine 1\nm2\nmerged upstream 3\n",
    );
    dir_sb.assert_paths(
        &["rules/auto.txt", "rules/merged.txt"],
        &["rules/hidden.txt"],
    );
    dir_sb.clean_base();

    // 2. Delete pattern -> plain add -> replace; add --override -> override.
    let pat_sb = Sandbox::new(&[
        ("auto/SPEC.md", b"s1\ns2\ns3\n"),
        ("merged/SPEC.md", b"p1\np2\np3\n"),
        ("hidden/SPEC.md", b"hidden spec\n"),
    ])
    .initialized();
    pat_sb.run("rm --pattern SPEC.md");
    pat_sb.write("auto/SPEC.md", b"auto spec mine\n");
    pat_sb.run("add auto/SPEC.md");
    pat_sb.write("merged/SPEC.md", b"merged spec mine 1\np2\np3\n");
    pat_sb.run("add --override merged/SPEC.md");
    pat_sb.run(&["commit", "-m", "pattern mixed"]);
    let mf = manifest(&pat_sb.root);
    assert_eq!(mf["entries"]["auto/SPEC.md"]["kind"], "replace");
    assert!(mf["entries"]["auto/SPEC.md"]["base"].is_null());
    assert_eq!(mf["entries"]["merged/SPEC.md"]["kind"], "override");
    assert!(mf["entries"]["merged/SPEC.md"]["base"].is_object());
    pat_sb.assert_paths(&["auto/SPEC.md", "merged/SPEC.md"], &["hidden/SPEC.md"]);
    pat_sb.upstream(&[
        ("auto/SPEC.md", Some(b"auto spec upstream\n")),
        ("merged/SPEC.md", Some(b"p1\np2\nmerged spec upstream 3\n")),
        ("hidden/SPEC.md", Some(b"hidden spec upstream\n")),
    ]);
    pat_sb.run("sync");
    pat_sb.assert_file("auto/SPEC.md", b"auto spec mine\n");
    pat_sb.assert_file(
        "merged/SPEC.md",
        b"merged spec mine 1\np2\nmerged spec upstream 3\n",
    );
    pat_sb.assert_paths(&["auto/SPEC.md", "merged/SPEC.md"], &["hidden/SPEC.md"]);
    pat_sb.clean_base();
}

#[test]
fn switch_replace_to_override_flag_conflicts_and_untracked_add_hint() {
    let sandbox = Sandbox::new(&[("rep.txt", b"v1 line 1\nv1 line 2\nv1 line 3\n")]).initialized();
    sandbox.write("rep.txt", b"mine line 1\nv2 line 2\nv2 line 3\n");
    sandbox.run("add --replace rep.txt");
    sandbox.write("notes.txt", b"untracked note\n");
    sandbox.run("add notes.txt");
    sandbox.run("commit -m initial");

    // Mutual exclusion of --replace and --override is rejected by CLI (clap exit code 2).
    sandbox.cli("add --replace --override rep.txt", 2);

    // Existing untracked Add with --replace without --force prints normal restage hint.
    let untracked_replace = sandbox
        .run("add --replace notes.txt")
        .stdout_text()
        .into_owned();
    assert!(
        untracked_replace.contains("already owned \"notes.txt\"; use --force to restage")
            && !untracked_replace.contains("switch to replace"),
        "{untracked_replace}"
    );
    let untracked_override = sandbox
        .run("add --override notes.txt")
        .stdout_text()
        .into_owned();
    assert!(
        untracked_override.contains("already owned \"notes.txt\"; use --force to restage")
            && !untracked_override.contains("switch to override"),
        "{untracked_override}"
    );

    // Upstream advances while rep.txt is still replace.
    sandbox.upstream(&[("rep.txt", Some(b"v2 line 1\nv2 line 2\nv2 line 3\n"))]);
    sandbox.run("sync");
    sandbox.assert_file("rep.txt", b"mine line 1\nv2 line 2\nv2 line 3\n");
    assert_eq!(
        manifest(&sandbox.root)["entries"]["rep.txt"]["kind"],
        "replace"
    );

    // Without --force, add --override skips and hints to switch to override.
    let skipped = sandbox
        .run("add --override rep.txt")
        .stdout_text()
        .into_owned();
    assert!(
        skipped.contains("already owned \"rep.txt\"; use --force to restage or switch to override"),
        "{skipped}"
    );
    assert_eq!(
        manifest(&sandbox.root)["entries"]["rep.txt"]["kind"],
        "replace"
    );

    // With --override --force, switch back to override against the CURRENT base (v2).
    sandbox.run("add --override --force rep.txt");
    sandbox.run(&["commit", "-m", "switch back to override"]);
    let mf = manifest(&sandbox.root);
    assert_eq!(mf["entries"]["rep.txt"]["kind"], "override");
    let expected_base = serde_json::json!({
        "mode": "100644",
        "data": base64_encode(b"v2 line 1\nv2 line 2\nv2 line 3\n"),
    });
    assert_eq!(mf["entries"]["rep.txt"]["base"], expected_base);

    // Future upstream edit merges cleanly against v2.
    sandbox.upstream(&[("rep.txt", Some(b"v2 line 1\nv2 line 2\nv3 line 3\n"))]);
    sandbox.run("sync");
    sandbox.assert_file("rep.txt", b"mine line 1\nv2 line 2\nv3 line 3\n");
    sandbox.clean_base();
}

fn base64_encode(input: &[u8]) -> String {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    STANDARD.encode(input)
}
