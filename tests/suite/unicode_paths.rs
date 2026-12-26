#![cfg(test)]
use crate::support;
use std::{fs, os::unix::fs::MetadataExt as _, path::Path};
use support::{Sandbox, assert_file, cli_code, clone_base, git_ok, run};

const NFC: &str = "é";
const NFD: &str = "e\u{301}";

fn repository(precompose: &str) -> Sandbox {
    let repo = Sandbox::new(&[]);
    let config = ["config", "core.precomposeunicode", precompose];
    repo.git(&config);
    repo.init();
    repo.overlay(&config);
    repo
}

fn stage_base(root: &Path) {
    git_ok(root, "add --all");
    assert!(git_ok(root, "diff --cached --name-only").is_empty());
}

#[test]
fn canonical_alias_cannot_replace_a_base_or_overlay_index_entry() {
    for precompose in ["true", "false"] {
        for base in [true, false] {
            let repo = repository(precompose);
            if base {
                repo.write(NFC, b"base\n");
                repo.commit_base(&[NFC], "base file");
            } else {
                repo.own_file(NFC, b"first staged only\n");
            }
            let before = repo.metadata();
            repo.write(NFD, b"second working bytes\n");
            repo.cli(&["add", NFD], 1);
            assert_eq!(repo.metadata(), before);
            repo.overlay("gc --prune=now");
            if !base {
                assert_eq!(repo.overlay("show :é"), b"first staged only\n");
            }
            repo.assert_file(NFD, b"second working bytes\n");
        }
    }
}

#[test]
fn single_decomposed_path_keeps_exact_spelling_through_owned_lifecycle() {
    for precompose in ["true", "false"] {
        let repo = repository(precompose);
        repo.commit_file(NFD, b"private\n", "decomposed");
        let indexed = repo.overlay("-c core.precomposeunicode=false ls-files -z");
        assert!(indexed.split(|b| *b == 0).any(|p| p == NFD.as_bytes()));
        for data in [b"private\n".as_slice(), b"edited private\n"] {
            if data != b"private\n" {
                repo.write(NFD, data);
                repo.run("commit -m edited");
            }
            repo.run("detach");
            repo.assert_paths(&[], &[NFD]);
            repo.run("attach");
            repo.assert_file(NFD, data);
        }
        stage_base(&repo.root);
        repo.run("doctor");
    }
}

#[test]
fn manifest_rejects_canonical_case_and_ancestor_aliases() {
    for names in [
        [NFC, NFD],
        ["É", NFD],
        ["É", "e\u{301}/child"],
        ["Parent", "parent/child"],
    ] {
        let repo = repository("false");
        let entries: serde_json::Map<_, _> = names
            .into_iter()
            .map(|name| (name.into(), serde_json::json!({"kind":"add","base":null})))
            .collect();
        let bytes =
            serde_json::to_vec(&serde_json::json!({"version":2,"entries":entries})).unwrap();
        repo.write(".overgit/manifest.json", &bytes);
        repo.cli("list", 1);
        repo.assert_file(".overgit/manifest.json", &bytes);
    }
}

#[test]
fn decomposed_paths_survive_local_clone_pull_and_sibling_exclusions() {
    let repo = repository("true");
    repo.commit_file(NFD, b"initial private\n", "initial");
    let copy = repo.temporary.path().join("copy");
    clone_base(&repo.root, &repo.root, &copy);
    cli_code(
        &copy,
        &["clone", repo.root.join(".overgit/gitdir").to_str().unwrap()],
        0,
    );
    assert_file(&copy, NFD, b"initial private\n");
    repo.write(NFD, b"updated private\n");
    repo.run("commit -m updated");
    cli_code(&copy, "pull --ff-only", 0);
    assert_file(&copy, NFD, b"updated private\n");
    stage_base(&copy);
    let sibling = repo.temporary.path().join("linked");
    cli_code(
        &copy,
        &["worktree", "add", sibling.to_str().unwrap(), "-b", "linked"],
        0,
    );
    cli_code(&copy, "detach", 0);
    stage_base(&sibling);
    cli_code(&copy, "attach", 0);
}

#[test]
fn normalization_variants_are_reserved_in_base_exclusions() {
    for precompose in ["true", "false"] {
        let repo = repository(precompose);
        repo.write(NFD, b"private\n");
        // On normalization-insensitive filesystems, an NFC argument may name an NFD entry.
        let spelling = if repo.root.join(NFC).exists() {
            NFC
        } else {
            NFD
        };
        repo.run(&["add", spelling]);
        stage_base(&repo.root);
        for alias in [NFC, NFD] {
            repo.git(&["check-ignore", "--no-index", alias]);
        }
    }
}

#[test]
fn exact_decomposed_base_and_canonical_gitlink_ancestors_are_protected() {
    let repo = repository("true");
    repo.write(NFD, b"base bytes\n");
    repo.git(&["-c", "core.precomposeunicode=false", "add", NFD]);
    repo.git("commit -m 'decomposed base'");
    repo.own_file(NFD, b"private override\n");
    repo.run("detach");
    repo.assert_file(NFD, b"base bytes\n");
    repo.run("attach");
    repo.assert_file(NFD, b"private override\n");
    stage_base(&repo.root);
    let head = String::from_utf8(repo.git("rev-parse HEAD")).unwrap();
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "160000",
        head.trim(),
        "É-module",
    ]);
    let child = "e\u{301}-module/child";
    repo.write(child, b"submodule content\n");
    let before = repo.metadata();
    repo.cli(&["add", child], 1);
    assert_eq!(repo.metadata(), before);
}

#[test]
fn existing_distinct_unowned_normalized_sibling_is_not_hidden() {
    let repo = repository("false");
    repo.write(NFC, b"unowned sibling\n");
    repo.write(NFD, b"requested overlay\n");
    let root = &repo.root;
    if fs::metadata(root.join(NFC)).unwrap().ino() == fs::metadata(root.join(NFD)).unwrap().ino() {
        return; // This filesystem cannot represent distinct canonical siblings.
    }
    let before = repo.metadata();
    let reject = |name| {
        repo.cli(&["add", name], 1);
        assert_eq!(repo.metadata(), before);
    };
    reject(NFD);
    repo.assert_file(NFC, b"unowned sibling\n");
    repo.assert_file(NFD, b"requested overlay\n");
    for name in [NFC, NFD] {
        run("git", root, &["check-ignore", "--no-index", name], 1);
    }
    fs::remove_file(root.join(NFD)).unwrap();
    fs::hard_link(root.join(NFC), root.join(NFD)).unwrap();
    reject(NFD);
    repo.write("édir/file", b"unowned nested sibling\n");
    fs::create_dir(root.join("e\u{301}dir")).unwrap();
    fs::hard_link(root.join("édir/file"), root.join("e\u{301}dir/file")).unwrap();
    reject("e\u{301}dir/file");
}
