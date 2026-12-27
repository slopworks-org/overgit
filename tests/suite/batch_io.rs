#![cfg(test)]
//! Real-Git regression and subprocess-bound tests for batched Git I/O.
use crate::support;

use std::{
    fs,
    os::unix::{fs::symlink, process::ExitStatusExt as _},
    path::Path,
};
use support::{OutputExt as _, Sandbox, checked};

#[test]
fn autocrlf_and_core_eol_preserve_exact_bytes_across_doctor_detach_and_attach() {
    // 1. core.autocrlf = true
    {
        let repo = Sandbox::new(&[
            ("a.txt", b"line1\nline2\n"),
            ("b.txt", b"second1\nsecond2\n"),
            ("c.txt", b"third1\nthird2\n"),
        ])
        .initialized();
        repo.git("config core.autocrlf true");
        for (name, body) in [
            ("a.txt", b"overlay a\n"),
            ("b.txt", b"overlay b\n"),
            ("c.txt", b"overlay c\n"),
        ] {
            repo.write(name, body);
        }
        repo.run("add a.txt b.txt c.txt");
        repo.run("commit --no-all -m owned");
        assert!(
            repo.run("doctor --porcelain")
                .json()
                .as_array()
                .unwrap()
                .is_empty()
        );

        repo.run("detach");
        repo.assert_file("a.txt", b"line1\r\nline2\r\n");
        repo.assert_file("b.txt", b"second1\r\nsecond2\r\n");
        repo.assert_file("c.txt", b"third1\r\nthird2\r\n");
        repo.run("attach");
        repo.assert_file("a.txt", b"overlay a\n");
        repo.assert_file("b.txt", b"overlay b\n");
        repo.assert_file("c.txt", b"overlay c\n");
        assert!(
            repo.run("doctor --porcelain")
                .json()
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    // 2. core.eol = crlf with text attribute
    {
        let repo = Sandbox::new(&[
            (".gitattributes", b"*.txt text\n"),
            ("one.txt", b"hello\nworld\n"),
            ("two.txt", b"alpha\nbeta\n"),
        ])
        .initialized();
        repo.git("config core.eol crlf");
        repo.write("one.txt", b"custom one\n");
        repo.write("two.txt", b"custom two\n");
        repo.run("add one.txt two.txt");
        repo.run("commit --no-all -m owned");
        assert!(
            repo.run("doctor --porcelain")
                .json()
                .as_array()
                .unwrap()
                .is_empty()
        );

        repo.run("detach");
        repo.assert_file("one.txt", b"hello\r\nworld\r\n");
        repo.assert_file("two.txt", b"alpha\r\nbeta\r\n");
        repo.run("attach");
        repo.assert_file("one.txt", b"custom one\n");
        repo.assert_file("two.txt", b"custom two\n");
    }
}

#[test]
fn gitattributes_filters_preserve_exact_bytes_across_doctor_detach_and_attach() {
    let repo = Sandbox::new(&[
        (
            ".gitattributes",
            b"crlf.txt text eol=crlf\nlf.txt text eol=lf\nident.txt ident\nsmudged.txt filter=prefix\n",
        ),
        ("plain1.txt", b"plain 1\n"),
        ("plain2.txt", b"plain 2\n"),
        ("crlf.txt", b"a\nb\n"),
        ("lf.txt", b"c\nd\n"),
        ("ident.txt", b"$Id$\n"),
        ("smudged.txt", b"raw body\n"),
    ])
    .initialized();
    repo.git("config filter.prefix.smudge 'sed \"s/^/SMUDGED:/\"'");
    repo.git("config filter.prefix.clean 'sed \"s/^SMUDGED://\"'");
    repo.git("config filter.prefix.required true");

    let ident_oid = String::from_utf8(repo.git("rev-parse HEAD:ident.txt")).unwrap();
    let expected_ident = format!("$Id: {} $\n", ident_oid.trim()).into_bytes();

    for name in [
        "plain1.txt",
        "plain2.txt",
        "crlf.txt",
        "lf.txt",
        "ident.txt",
        "smudged.txt",
    ] {
        repo.write(name, format!("overlay {name}\n").as_bytes());
    }
    repo.run("add plain1.txt plain2.txt crlf.txt lf.txt ident.txt smudged.txt");
    repo.run("commit --no-all -m mixed");
    let findings = repo.run("doctor --porcelain").json();
    assert!(
        findings.as_array().unwrap().is_empty(),
        "unexpected doctor findings: {findings}"
    );

    repo.run("detach");
    repo.assert_file("plain1.txt", b"plain 1\n");
    repo.assert_file("plain2.txt", b"plain 2\n");
    repo.assert_file("crlf.txt", b"a\r\nb\r\n");
    repo.assert_file("lf.txt", b"c\nd\n");
    repo.assert_file("ident.txt", &expected_ident);
    repo.assert_file("smudged.txt", b"SMUDGED:raw body\n");

    repo.run("attach");
    for name in [
        "plain1.txt",
        "plain2.txt",
        "crlf.txt",
        "lf.txt",
        "ident.txt",
        "smudged.txt",
    ] {
        repo.assert_file(name, format!("overlay {name}\n").as_bytes());
    }
    let findings = repo.run("doctor --porcelain").json();
    assert!(
        findings.as_array().unwrap().is_empty(),
        "unexpected doctor findings: {findings}"
    );
}

#[test]
fn smudge_filter_creating_replace_ref_is_observed_in_doctor_detach_and_attach() {
    let repo = Sandbox::new(&[
        ("a.txt", b"base a\n"),
        ("b.txt", b"base b\n"),
        ("c.txt", b"base c\n"),
    ])
    .initialized();
    repo.write("a.txt", b"overlay a\n");
    repo.write("b.txt", b"overlay b\n");
    repo.write("c.txt", b"overlay c\n");
    repo.run("add a.txt b.txt c.txt");
    repo.run("commit --no-all -m owned");

    let oid_c = String::from_utf8(repo.overlay("rev-parse :c.txt")).unwrap();
    let replacement =
        String::from_utf8(repo.overlay_input(&["hash-object", "-w", "--stdin"], b"replaced c\n"))
            .unwrap();
    let replace_ref = format!("refs/replace/{}", oid_c.trim());

    repo.write(".git/info/attributes", b"b.txt filter=pub-replace\n");
    repo.write(
        ".git/pub-replace",
        format!(
            "set -eu\ngit --git-dir=.overgit/gitdir update-ref {replace_ref} {}\ncat\n",
            replacement.trim()
        )
        .as_bytes(),
    );
    repo.git("config filter.pub-replace.smudge 'sh .git/pub-replace'");
    repo.git("config filter.pub-replace.required true");

    // doctor reads a.txt (spawns batch reader), then b.txt (runs smudge filter which
    // publishes refs/replace for c.txt), then c.txt (must observe the replacement).
    let doctor_out = repo.run("doctor --porcelain").json();
    assert!(doctor_out.as_array().unwrap().is_empty());
    assert_eq!(repo.overlay("show :c.txt"), b"replaced c\n");

    // Reset replace ref and verify detach + attach also observe the newly created replacement.
    repo.overlay(&["update-ref", "-d", &replace_ref]);
    repo.run("detach");
    repo.assert_file("a.txt", b"base a\n");
    repo.assert_file("b.txt", b"base b\n");
    repo.assert_file("c.txt", b"base c\n");

    // During attach, b.txt triggers the smudge filter again, publishing refs/replace for
    // c.txt; the fresh batch reader must observe that replacement when mounting c.txt.
    repo.overlay(&["update-ref", "-d", &replace_ref]);
    repo.run("attach");
    repo.assert_file("a.txt", b"overlay a\n");
    repo.assert_file("b.txt", b"overlay b\n");
    repo.assert_file("c.txt", b"replaced c\n");
}

#[test]
fn modes_binary_empty_large_blobs_and_recovery_roundtrip() {
    let large_base: Vec<u8> = (0..1_500_000_usize)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let large_overlay: Vec<u8> = (0..1_600_000_usize)
        .map(|i| u8::try_from((i * 7 + 13) % 251).unwrap())
        .collect();
    let binary = b"\x00\x01\x02\xff\xfe\x00binary\n".to_vec();

    let repo = Sandbox::new(&[
        ("large.bin", &large_base),
        ("script.sh", b"#!/bin/sh\necho base\n"),
        ("empty.txt", b""),
        ("base.bin", b"base-bin\0\xff"),
    ])
    .initialized();
    repo.chmod("script.sh", 0o755);
    repo.git("add script.sh");
    repo.git("commit -m 'exec base'");

    repo.write("large.bin", &large_overlay);
    repo.write("script.sh", b"#!/bin/sh\necho overlay\n");
    repo.chmod("script.sh", 0o755);
    repo.write("empty.txt", b"");
    repo.write("base.bin", &binary);
    repo.write("extra_empty", b"");
    symlink("script.sh", repo.root.join("link_to_script")).unwrap();

    repo.run("add large.bin script.sh empty.txt base.bin extra_empty link_to_script");
    repo.run("commit --no-all -m 'diverse payloads'");
    let findings = repo.run("doctor --porcelain").json();
    assert!(
        findings.as_array().unwrap().is_empty(),
        "unexpected doctor findings: {findings}"
    );

    // Detach and verify every type and payload is restored to base.
    repo.run("detach");
    repo.assert_file("large.bin", &large_base);
    repo.assert_file("script.sh", b"#!/bin/sh\necho base\n");
    assert_ne!(repo.mode("script.sh") & 0o111, 0);
    repo.assert_file("empty.txt", b"");
    repo.assert_file("base.bin", b"base-bin\0\xff");
    assert!(!repo.root.join("extra_empty").exists());
    assert!(!repo.root.join("link_to_script").exists());

    // Attach and verify every type and payload is restored to overlay.
    repo.run("attach");
    repo.assert_file("large.bin", &large_overlay);
    repo.assert_file("script.sh", b"#!/bin/sh\necho overlay\n");
    assert_ne!(repo.mode("script.sh") & 0o111, 0);
    repo.assert_file("empty.txt", b"");
    repo.assert_file("base.bin", &binary);
    repo.assert_file("extra_empty", b"");
    assert_eq!(
        fs::read_link(repo.root.join("link_to_script")).unwrap(),
        Path::new("script.sh")
    );
    let findings = repo.run("doctor --porcelain").json();
    assert!(
        findings.as_array().unwrap().is_empty(),
        "unexpected doctor findings: {findings}"
    );

    // Interrupt a detach mid-flight after mutation.json is written, then recover with doctor --fix.
    let killed = repo
        .wrapped_cli(
            r#"
case " $* " in *" update-index --no-skip-worktree "*)
    kill -KILL "$PPID"
    exit 0 ;;
esac"#,
        )
        .arg("detach")
        .output()
        .unwrap();
    assert_eq!(killed.status.signal(), Some(9));
    assert!(repo.root.join(".overgit/local/mutation.json").is_file());

    repo.run("doctor --fix");
    assert!(!repo.root.join(".overgit/local/mutation.json").exists());
    assert!(!repo.root.join(".overgit/local/detached.json").exists());
    repo.assert_file("large.bin", &large_overlay);
    repo.assert_file("script.sh", b"#!/bin/sh\necho overlay\n");
    assert_ne!(repo.mode("script.sh") & 0o111, 0);
    repo.assert_file("empty.txt", b"");
    repo.assert_file("base.bin", &binary);
    repo.assert_file("extra_empty", b"");
    assert_eq!(
        fs::read_link(repo.root.join("link_to_script")).unwrap(),
        Path::new("script.sh")
    );
    let findings = repo.run("doctor --porcelain").json();
    assert!(
        findings
            .as_array()
            .unwrap()
            .iter()
            .all(|finding| finding["severity"] != "warning"),
        "unexpected warning findings after recovery: {findings}"
    );
}

#[test]
fn special_filenames_and_masks_roundtrip_across_detach_attach_and_doctor_fix() {
    let special_names = [
        "-leading-dash.txt",
        "dir/with space.txt",
        "dir/with\ttab.txt",
        "dir/[glob]*?.txt",
        "dir/caf\u{e9}.txt",
    ];
    let repo = Sandbox::new(&[
        ("-leading-dash.txt", b"base dash\n"),
        ("dir/with space.txt", b"base space\n"),
        ("dir/with\ttab.txt", b"base tab\n"),
        ("dir/[glob]*?.txt", b"base glob\n"),
        ("dir/caf\u{e9}.txt", b"base cafe\n"),
        ("opaque/a.txt", b"opaque a\n"),
        ("opaque/sub/b.txt", b"opaque b\n"),
        ("docs/SPEC.md", b"base spec 1\n"),
        ("nested/SPEC.md", b"base spec 2\n"),
    ])
    .initialized();

    for name in special_names {
        repo.write(name, format!("overlay {name}\n").as_bytes());
    }
    let mut add_args = vec!["add", "--"];
    add_args.extend(special_names);
    repo.run(&add_args);
    repo.run("rm opaque");
    repo.run("rm --pattern SPEC.md");
    repo.run("commit --no-all -m 'specials and masks'");

    assert!(!repo.root.join("opaque/a.txt").exists());
    assert!(!repo.root.join("opaque/sub/b.txt").exists());
    assert!(!repo.root.join("docs/SPEC.md").exists());
    assert!(!repo.root.join("nested/SPEC.md").exists());

    repo.run("detach");
    for name in special_names {
        let base_body = match name {
            "-leading-dash.txt" => b"base dash\n".as_slice(),
            "dir/with space.txt" => b"base space\n".as_slice(),
            "dir/with\ttab.txt" => b"base tab\n".as_slice(),
            "dir/[glob]*?.txt" => b"base glob\n".as_slice(),
            "dir/caf\u{e9}.txt" => b"base cafe\n".as_slice(),
            _ => unreachable!(),
        };
        repo.assert_file(name, base_body);
    }
    repo.assert_file("opaque/a.txt", b"opaque a\n");
    repo.assert_file("opaque/sub/b.txt", b"opaque b\n");
    repo.assert_file("docs/SPEC.md", b"base spec 1\n");
    repo.assert_file("nested/SPEC.md", b"base spec 2\n");

    repo.run("attach");
    for name in special_names {
        repo.assert_file(name, format!("overlay {name}\n").as_bytes());
    }
    assert!(!repo.root.join("opaque/a.txt").exists());
    assert!(!repo.root.join("docs/SPEC.md").exists());

    // Simulate drift inside masks (recreated base files) and fix via doctor --fix.
    repo.write("opaque/a.txt", b"opaque a\n");
    repo.write("docs/SPEC.md", b"base spec 1\n");
    repo.cli("doctor --porcelain", 4);
    repo.run("doctor --fix");
    assert!(!repo.root.join("opaque/a.txt").exists());
    assert!(!repo.root.join("docs/SPEC.md").exists());
}

#[test]
fn replace_refs_packed_objects_and_split_indexes_work_across_lifecycle_and_recovery() {
    let repo = Sandbox::new(&[
        ("f0.txt", b"base 0\n"),
        ("f1.txt", b"base 1\n"),
        ("f2.txt", b"base 2\n"),
        ("f3.txt", b"base 3\n"),
        ("f4.txt", b"base 4\n"),
    ])
    .initialized();
    for i in 0..5 {
        repo.write(&format!("f{i}.txt"), format!("overlay {i}\n").as_bytes());
    }
    repo.run("add f0.txt f1.txt f2.txt f3.txt f4.txt");
    repo.run("commit --no-all -m owned");

    // Create a git replace ref in the overlay repo for f2.txt.
    let old_oid = String::from_utf8(repo.overlay("rev-parse :f2.txt")).unwrap();
    let new_oid =
        String::from_utf8(repo.overlay_input(&["hash-object", "-w", "--stdin"], b"replaced 2\n"))
            .unwrap();
    repo.overlay(&["replace", old_oid.trim(), new_oid.trim()]);
    repo.write("f2.txt", b"replaced 2\n");

    // Pack both repos and enable split indexes.
    repo.git("gc --prune=now");
    repo.git("update-index --split-index");
    repo.overlay("gc --prune=now");
    repo.overlay("update-index --split-index");

    let findings = repo.run("doctor --porcelain").json();
    assert!(
        findings.as_array().unwrap().is_empty(),
        "unexpected doctor findings: {findings}"
    );

    repo.run("detach");
    for i in 0..5 {
        repo.assert_file(&format!("f{i}.txt"), format!("base {i}\n").as_bytes());
    }
    repo.run("attach");
    repo.assert_file("f0.txt", b"overlay 0\n");
    repo.assert_file("f1.txt", b"overlay 1\n");
    repo.assert_file("f2.txt", b"replaced 2\n");
    repo.assert_file("f3.txt", b"overlay 3\n");
    repo.assert_file("f4.txt", b"overlay 4\n");

    // Interrupt attach after detaching, then verify doctor --fix recovers cleanly with
    // packed objects + split indexes + replace refs active.
    repo.run("detach");
    let killed = repo
        .wrapped_cli(
            r#"
case " $* " in *" update-index --skip-worktree "*)
    kill -KILL "$PPID"
    exit 0 ;;
esac"#,
        )
        .arg("attach")
        .output()
        .unwrap();
    assert_eq!(killed.status.signal(), Some(9));
    assert!(repo.root.join(".overgit/local/mutation.json").is_file());

    repo.run("doctor --fix");
    assert!(!repo.root.join(".overgit/local/mutation.json").exists());
    // Rollback returned to detached state; re-attach and verify everything is intact.
    repo.run("attach");
    repo.assert_file("f2.txt", b"replaced 2\n");
    let findings = repo.run("doctor --porcelain").json();
    assert!(
        findings.as_array().unwrap().is_empty(),
        "unexpected doctor findings: {findings}"
    );
}

#[test]
fn linked_worktrees_detach_attach_and_refuse_broken_sibling() {
    let repo = Sandbox::new(&[("shared.txt", b"base shared\n")]).initialized();
    repo.write("shared.txt", b"main override\n");
    repo.write("main-private.txt", b"main private\n");
    repo.run("add shared.txt main-private.txt");
    repo.run("commit --no-all -m main-owned");

    let sibling = repo.temporary.path().join("linked");
    repo.run(&["worktree", "add", sibling.to_str().unwrap(), "-b", "linked"]);
    fs::write(sibling.join("sibling-private.txt"), b"sibling private\n").unwrap();
    support::cli_code(&sibling, "add sibling-private.txt", 0);
    support::cli_code(&sibling, "commit --no-all -m sibling-owned", 0);

    // Add a file owned only by the main worktree (not in the sibling's manifest).
    repo.write("main-only.txt", b"only in main\n");
    repo.run("add main-only.txt");
    repo.run("commit --no-all -m main-only");

    // Detach and attach in main worktree must preserve sibling exclusions while dropping main-only.
    repo.run("detach");
    let exclude_detached = String::from_utf8(repo.read(".git/info/exclude")).unwrap();
    assert!(exclude_detached.contains("/sibling-private.txt"));
    assert!(exclude_detached.contains("/main-private.txt"));
    assert!(!exclude_detached.contains("/main-only.txt"));

    repo.run("attach");
    let exclude_attached = String::from_utf8(repo.read(".git/info/exclude")).unwrap();
    assert!(exclude_attached.contains("/sibling-private.txt"));
    assert!(exclude_attached.contains("/main-only.txt"));

    // Corrupt sibling's .git file and ensure mutations refuse unknown excludes.
    fs::write(sibling.join(".git"), b"gitdir: /nonexistent/broken/repo\n").unwrap();
    repo.write("refused.txt", b"not yet owned\n");
    let before = repo.metadata();
    repo.cli("add refused.txt", 1);
    assert_eq!(repo.metadata(), before);
    repo.cli("detach", 1);
}

#[test]
fn git_flush_zero_does_not_deadlock_doctor_detach_or_attach() {
    let repo = Sandbox::new(&[
        ("a.txt", b"base a\n"),
        ("b.txt", b"base b\n"),
        ("c.txt", b"base c\n"),
        ("d.txt", b"base d\n"),
    ])
    .initialized();
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        repo.write(name, format!("overlay {name}\n").as_bytes());
    }
    repo.run("add a.txt b.txt c.txt d.txt");
    repo.run("commit --no-all -m owned");

    for flush_value in ["0", "false"] {
        let out = checked(
            repo.command(support::OVERGIT)
                .env("GIT_FLUSH", flush_value)
                .args(["doctor", "--porcelain"]),
            0,
        );
        assert!(out.json().as_array().unwrap().is_empty());
    }

    checked(
        repo.command(support::OVERGIT)
            .env("GIT_FLUSH", "0")
            .arg("detach"),
        0,
    );
    repo.assert_file("a.txt", b"base a\n");
    repo.assert_file("d.txt", b"base d\n");

    checked(
        repo.command(support::OVERGIT)
            .env("GIT_FLUSH", "0")
            .arg("attach"),
        0,
    );
    repo.assert_file("a.txt", b"overlay a.txt\n");
    repo.assert_file("d.txt", b"overlay d.txt\n");
}

#[test]
fn masked_base_gitattributes_matches_live_cat_file_filters() {
    let repo = Sandbox::new(&[
        (".gitattributes", b"*.txt text eol=crlf\n"),
        ("dir/.gitattributes", b"file.txt -eol\n"),
        ("dir/file.txt", b"line1\nline2\n"),
    ])
    .initialized();
    // Whiteout dir/.gitattributes so it is tracked in the base index but absent on disk,
    // while overriding dir/file.txt. Live `git cat-file --filters` ignores the index's
    // dir/.gitattributes and applies root `*.txt text eol=crlf` -> CRLF bytes.
    repo.run("rm dir/.gitattributes");
    repo.run("commit --no-all -m 'mask nested attributes'");
    repo.write("dir/file.txt", b"overlay text\n");
    repo.run("add dir/file.txt");
    repo.run("commit --no-all -m 'override dir/file.txt'");

    assert!(!repo.root.join("dir/.gitattributes").exists());
    let live = repo.git("cat-file --filters --path=dir/file.txt HEAD:dir/file.txt");
    assert_eq!(live, b"line1\r\nline2\r\n");

    let findings = repo.run("doctor --porcelain").json();
    assert!(
        findings.as_array().unwrap().is_empty(),
        "unexpected doctor findings: {findings}"
    );

    repo.run("detach");
    // Detach must match live `cat-file --filters` (CRLF, not raw LF) for dir/file.txt
    // and restore dir/.gitattributes.
    repo.assert_file("dir/file.txt", b"line1\r\nline2\r\n");
    repo.assert_file("dir/.gitattributes", b"file.txt -eol\n");

    repo.run("attach");
    repo.assert_file("dir/file.txt", b"overlay text\n");
    assert!(!repo.root.join("dir/.gitattributes").exists());
    let findings = repo.run("doctor --porcelain").json();
    assert!(
        findings
            .as_array()
            .unwrap()
            .iter()
            .all(|finding| finding["severity"] != "warning"),
        "unexpected warning findings after re-attach: {findings}"
    );
}

#[test]
fn smudge_filter_replace_ref_evicts_shared_overlay_oid_from_cache() {
    let repo = Sandbox::new(&[
        ("a.txt", b"base a\n"),
        ("b.txt", b"base b\n"),
        ("c.txt", b"base c\n"),
    ])
    .initialized();
    // a.txt and c.txt share the exact same overlay blob OID.
    repo.write("a.txt", b"shared overlay\n");
    repo.write("b.txt", b"overlay b\n");
    repo.write("c.txt", b"shared overlay\n");
    repo.run("add a.txt b.txt c.txt");
    repo.run("commit --no-all -m owned");

    let shared_oid = String::from_utf8(repo.overlay("rev-parse :a.txt")).unwrap();
    let oid_c = String::from_utf8(repo.overlay("rev-parse :c.txt")).unwrap();
    assert_eq!(shared_oid, oid_c);

    let replacement = String::from_utf8(
        repo.overlay_input(&["hash-object", "-w", "--stdin"], b"replaced shared\n"),
    )
    .unwrap();
    let replace_ref = format!("refs/replace/{}", shared_oid.trim());

    repo.write(".git/info/attributes", b"b.txt filter=pub-shared-replace\n");
    repo.write(
        ".git/pub-shared-replace",
        format!(
            "set -eu\ngit --git-dir=.overgit/gitdir update-ref {replace_ref} {}\ncat\n",
            replacement.trim()
        )
        .as_bytes(),
    );
    repo.git("config filter.pub-shared-replace.smudge 'sh .git/pub-shared-replace'");
    repo.git("config filter.pub-shared-replace.required true");

    // 1. status --porcelain: a.txt caches the shared overlay OID, b.txt's smudge filter
    //    creates refs/replace/<shared_oid>, and c.txt MUST observe the replacement (dirty=true).
    let report = repo.run("status --porcelain").json();
    let row_a = support::row(&report["files"], &serde_json::json!({"path": "a.txt"})).unwrap();
    let row_c = support::row(&report["files"], &serde_json::json!({"path": "c.txt"})).unwrap();
    assert_eq!(row_a["dirty"], false);
    assert_eq!(row_c["dirty"], true);

    // 2. doctor --porcelain: after resetting the replace ref, doctor triggers b.txt's filter
    //    and observes the replacement on c.txt cleanly.
    repo.overlay(&["update-ref", "-d", &replace_ref]);
    let findings = repo.run("doctor --porcelain").json();
    assert!(findings.as_array().unwrap().is_empty());
    assert_eq!(repo.overlay("show :c.txt"), b"replaced shared\n");

    // 3. detach + attach: after resetting the replace ref before attach, a.txt caches the
    //    shared OID, b.txt's smudge filter publishes refs/replace/<shared_oid>, and c.txt
    //    must mount the replacement bytes rather than the evicted cached bytes.
    repo.overlay(&["update-ref", "-d", &replace_ref]);
    repo.run("detach");
    repo.assert_file("a.txt", b"base a\n");
    repo.assert_file("b.txt", b"base b\n");
    repo.assert_file("c.txt", b"base c\n");

    repo.overlay(&["update-ref", "-d", &replace_ref]);
    repo.run("attach");
    repo.assert_file("a.txt", b"shared overlay\n");
    repo.assert_file("b.txt", b"overlay b\n");
    repo.assert_file("c.txt", b"replaced shared\n");
}

#[test]
fn doctor_fix_invalidates_base_attributes_when_gitattributes_changes_mid_pass() {
    // Case 1: opaque-masked `sub/.gitattributes` visible on disk is removed mid-pass
    // before checking a drifted override `sub/after.txt` whose worktree matches CRLF.
    {
        let repo = Sandbox::new(&[
            (".gitattributes", b"*.txt text eol=crlf\n"),
            ("sub/!pre.txt", b"x\ny\n"),
            ("sub/.gitattributes", b"*.txt -eol\n"),
            ("sub/after.txt", b"line1\nline2\n"),
        ])
        .initialized();
        repo.run("rm --force sub");
        repo.commit_file("sub/after.txt", b"overlay after\n", "override after");

        // Recreate masked files on disk; `sub/!pre.txt` sorts before `sub/.gitattributes`
        // so base attribute caching warms while `sub/.gitattributes` is still present.
        repo.write("sub/!pre.txt", b"x\ny\n");
        repo.write("sub/.gitattributes", b"*.txt -eol\n");
        // Drift `sub/after.txt` to CRLF: matches live `cat-file --filters` ONLY after
        // `sub/.gitattributes` is removed mid-pass.
        repo.write("sub/after.txt", b"line1\r\nline2\r\n");

        repo.run("doctor --fix");
        assert!(!repo.root.join("sub/!pre.txt").exists());
        assert!(!repo.root.join("sub/.gitattributes").exists());
        let live = repo.git("cat-file --filters --path=sub/after.txt HEAD:sub/after.txt");
        assert_eq!(live, b"line1\r\nline2\r\n");
        repo.assert_file("sub/after.txt", b"overlay after\n");
        assert!(
            repo.run("doctor --porcelain")
                .json()
                .as_array()
                .unwrap()
                .iter()
                .all(|f| f["severity"] != "warning")
        );
    }

    // Case 2: managed `.gitattributes` restored mid-pass before checking `z.txt`.
    {
        let repo = Sandbox::new(&[
            ("-pre.txt", b"p1\np2\n"),
            (".gitattributes", b"*.txt -eol\n"),
            ("z.txt", b"z1\nz2\n"),
        ])
        .initialized();
        repo.write("-pre.txt", b"overlay pre\n");
        repo.write(".gitattributes", b"*.txt text eol=crlf\n");
        repo.write("z.txt", b"overlay z\n");
        repo.run("add -- -pre.txt .gitattributes z.txt");
        repo.run("commit --no-all -m 'managed gitattributes'");

        // Drift `.gitattributes` back to base (`-eol`) and `z.txt` to CRLF (matches live
        // `cat-file --filters` ONLY after `.gitattributes` is restored mid-pass).
        repo.write(".gitattributes", b"*.txt -eol\n");
        repo.write("z.txt", b"z1\r\nz2\r\n");

        repo.run("doctor --fix");
        repo.assert_file(".gitattributes", b"*.txt text eol=crlf\n");
        let live = repo.git("cat-file --filters --path=z.txt HEAD:z.txt");
        assert_eq!(live, b"z1\r\nz2\r\n");
        repo.assert_file("z.txt", b"overlay z\n");
        assert!(
            repo.run("doctor --porcelain")
                .json()
                .as_array()
                .unwrap()
                .iter()
                .all(|f| f["severity"] != "warning")
        );
    }
}

#[test]
fn doctor_fix_clears_assume_unchanged_in_batch_and_preserves_skip_worktree_matrix() {
    let repo = Sandbox::new(&[
        ("both.txt", b"base both\n"),
        ("assume only.txt", b"base assume\n"),
        ("-dash.txt", b"base dash\n"),
        ("unowned.txt", b"base unowned\n"),
        ("masked/staged.txt", b"base masked\n"),
    ])
    .initialized();
    for path in ["both.txt", "assume only.txt", "-dash.txt"] {
        repo.write(path, format!("overlay {path}\n").as_bytes());
    }
    repo.run("add -- both.txt 'assume only.txt' -dash.txt");
    repo.run("rm masked");
    repo.run("commit --no-all -m 'matrix setup'");

    // Stage a base change on a masked file and set assume-unchanged on it and unowned.txt.
    repo.git("update-index --no-skip-worktree -- masked/staged.txt");
    repo.write("masked/staged.txt", b"base edit\n");
    repo.git("add -- masked/staged.txt");

    let tag_for = |r: &Sandbox, path: &str| -> u8 {
        let out = r.git(&["ls-files", "-v", "-z", "--", path]);
        assert!(!out.is_empty(), "missing ls-files entry for {path:?}");
        out[0]
    };

    // Attached:
    // - both.txt: skip=true, assume=true -> skip=true, assume=false ('S')
    // - assume only.txt: skip=false, assume=true -> skip=true, assume=false ('S')
    // - -dash.txt: skip=false, assume=true -> skip=true, assume=false ('S')
    // - unowned.txt: assume=true -> unchanged ('h')
    // - masked/staged.txt: assume=true -> unchanged ('h')
    repo.git("update-index --no-skip-worktree -- 'assume only.txt' -dash.txt");
    repo.git(
        "update-index --assume-unchanged -- both.txt 'assume only.txt' -dash.txt unowned.txt masked/staged.txt",
    );
    assert_eq!(tag_for(&repo, "both.txt"), b's');
    assert_eq!(tag_for(&repo, "assume only.txt"), b'h');
    assert_eq!(tag_for(&repo, "-dash.txt"), b'h');

    repo.cli("doctor --fix", 4);
    assert_eq!(tag_for(&repo, "both.txt"), b'S');
    assert_eq!(tag_for(&repo, "assume only.txt"), b'S');
    assert_eq!(tag_for(&repo, "-dash.txt"), b'S');
    assert_eq!(tag_for(&repo, "unowned.txt"), b'h');
    assert_eq!(tag_for(&repo, "masked/staged.txt"), b'h');

    // Clean up staged masked file so detach works cleanly.
    repo.git("checkout HEAD -- masked/staged.txt");
    repo.git("update-index --no-assume-unchanged -- masked/staged.txt");
    repo.cli("doctor --fix", 4);
    repo.run("detach");

    // Detached:
    // - both.txt: skip=true, assume=true -> skip=true, assume=false ('S')
    // - assume only.txt: skip=false, assume=true -> skip=false, assume=false ('H')
    // - -dash.txt: skip=false, assume=true -> skip=false, assume=false ('H')
    repo.git("update-index --skip-worktree -- both.txt");
    repo.git("update-index --assume-unchanged -- both.txt 'assume only.txt' -dash.txt");
    assert_eq!(tag_for(&repo, "both.txt"), b's');
    assert_eq!(tag_for(&repo, "assume only.txt"), b'h');
    assert_eq!(tag_for(&repo, "-dash.txt"), b'h');

    repo.cli("doctor --fix", 4);
    assert_eq!(tag_for(&repo, "both.txt"), b'S');
    assert_eq!(tag_for(&repo, "assume only.txt"), b'H');
    assert_eq!(tag_for(&repo, "-dash.txt"), b'H');
    assert_eq!(tag_for(&repo, "unowned.txt"), b'h');
}
