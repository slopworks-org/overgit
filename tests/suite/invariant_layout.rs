use crate::support;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::json;
use support::{OutputExt as _, Sandbox, manifest};

#[test]
fn initializing_in_a_populated_base_submodule_refuses_before_creating_metadata() {
    let sub = Sandbox::new(&[("f", b"submodule file")]);
    let repo = Sandbox::new(&[]);
    repo.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        sub.root.to_str().unwrap(),
        "sub",
    ]);
    support::cli_code(&repo.root.join("sub"), "init", 1);
    repo.assert_paths(&[], &["sub/.overgit"]);
}

#[test]
fn all_single_leaf_ownership_layouts_round_trip_through_detach_and_release() {
    let path = "dir/note";
    for tracked in [false, true] {
        for mask in ["none", "pattern", "opaque"] {
            for entry in ["none", "file", "delete"] {
                if entry == "delete" && (!tracked || mask != "none") {
                    continue;
                }
                let mut files: Vec<(&str, &[u8])> = vec![("dir/anchor", b"anchor")];
                if tracked {
                    files.push((path, b"base"));
                }
                let repo = Sandbox::new(&files).initialized();
                let base_tree = repo.git("write-tree");
                match mask {
                    "pattern" => {
                        repo.run("rm --pattern note");
                    }
                    "opaque" => {
                        repo.run("rm dir");
                    }
                    _ => {}
                }
                if entry == "file" {
                    repo.own_file(path, b"private");
                } else if entry == "delete" {
                    repo.run(&["rm", path]);
                } else if !tracked {
                    repo.write(path, b"untracked");
                }
                let visible = if entry == "file" {
                    Some(b"private".as_slice())
                } else if !tracked {
                    Some(b"untracked".as_slice())
                } else if entry == "delete" || mask != "none" {
                    None
                } else {
                    Some(b"base".as_slice())
                };
                let owned = entry != "none" || (tracked && mask != "none");
                let mounted = repo.ownership_state();
                for pass in 0..2 {
                    if pass == 1 {
                        repo.run("attach");
                    }
                    assert_eq!(std::fs::read(repo.root.join(path)).ok().as_deref(), visible);
                    assert_eq!(repo.ownership_state(), mounted);
                    assert_eq!(repo.git("write-tree"), base_tree);
                    assert_eq!(
                        repo.overlay("ls-files -- dir/note").is_empty(),
                        entry != "file"
                    );
                    if tracked {
                        assert_eq!(
                            repo.git("ls-files -v -- dir/note")[0],
                            if owned { b'S' } else { b'H' }
                        );
                    }
                    repo.cli(&["which", path], i32::from(!owned));
                    repo.run("attach --dry-run");
                    if pass == 0 {
                        repo.run("detach");
                        repo.run("detach");
                        let detached = if tracked {
                            Some(b"base".as_slice())
                        } else if entry == "none" {
                            Some(b"untracked".as_slice())
                        } else {
                            None
                        };
                        assert_eq!(
                            std::fs::read(repo.root.join(path)).ok().as_deref(),
                            detached
                        );
                        if tracked {
                            assert_eq!(repo.git("ls-files -v -- dir/note")[0], b'H');
                        }
                        repo.cli("attach --dry-run", 4);
                    }
                }
                repo.run("untrack --all");
                assert_eq!(manifest(&repo.root), json!({"version":2, "entries":{}}));
                assert_eq!(repo.git("write-tree"), base_tree);
                repo.assert_file("dir/anchor", b"anchor");
                if tracked {
                    repo.assert_file(path, b"base");
                } else if entry == "file" {
                    repo.assert_paths(&[], &[path]);
                } else {
                    repo.assert_file(path, b"untracked");
                }
            }
        }
    }
}

#[test]
fn a_lossy_display_name_does_not_confer_ownership_on_a_distinct_git_path() {
    let repo = Sandbox::new(&[("f", b"same blob")]).initialized();
    repo.own_file("name-�", b"private");
    let oid = repo.git("rev-parse HEAD:f");
    let mut record = format!("100644 {}\t", str::from_utf8(&oid).unwrap().trim()).into_bytes();
    let raw = b"name-\xff";
    record.extend(raw);
    record.push(0);
    repo.git_input(&[], &["update-index", "-z", "--index-info"], &record);
    let report = repo.run("status --porcelain").json();
    assert!(
        support::row(
            &report["base_changes"],
            &json!({"path_utf8":false,"path_bytes":STANDARD.encode(raw)})
        )
        .is_some()
    );
}

#[test]
fn inspecting_a_masked_base_descendant_handles_a_file_in_the_overlay_layout() {
    let repo = Sandbox::new(&[("dir/tool/config", b"base")]).initialized();
    repo.run("rm dir");
    repo.own_file("dir/tool", b"private replacement");
    assert_eq!(
        repo.run("which --porcelain dir/tool/config").stdout,
        b"overlay\topaque\tdir/tool/config\0"
    );
    repo.run("sync --dry-run --only dir/tool/config");
}

#[test]
fn resolving_a_conflict_requires_the_upstream_version_the_decision_describes() {
    let repo = Sandbox::new(&[("f", b"fork\n")]).initialized();
    repo.commit_file("f", b"ours\n", "own");
    repo.upstream(&[("f", Some(b"first upstream\n"))]);
    repo.cli("sync", 3);
    repo.git("update-index --no-skip-worktree f");
    repo.write("f", b"second upstream\n");
    repo.commit_base(&["f"], "another update");
    let before = repo.metadata();
    repo.cli("resolve --take-upstream f", 1);
    repo.assert_file("f", b"second upstream\n");
    assert_eq!(repo.metadata(), before);
    repo.run("sync --abort");
    repo.cli("sync", 3);
    repo.run("resolve --take-upstream f");
    repo.assert_file("f", b"second upstream\n");
}
