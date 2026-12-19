#![cfg(test)]
//! Differential replay. `OVERGIT_BASELINE` must point to a saved release binary.
//! `cargo gc test --release --test performance_equivalence -- --include-ignored`
mod support;

use std::{
    env, fs,
    os::unix::{
        ffi::OsStrExt as _,
        fs::{PermissionsExt as _, symlink},
    },
    path::Path,
};
use support::{OVERGIT, Sandbox, checked, with_git_wrapper};

#[derive(Debug, PartialEq, Eq)]
struct Observation {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}
impl From<std::process::Output> for Observation {
    fn from(out: std::process::Output) -> Self {
        Self {
            code: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
        }
    }
}

fn original() -> String {
    env::var("OVERGIT_BASELINE").expect("absolute path to the original binary")
}

fn observe(repo: &Sandbox, binary: &str, args: &[&str]) -> Observation {
    repo.command(binary)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .output()
        .unwrap()
        .into()
}

// Capture modes, names and arbitrary bytes, including symlink targets. Git's
// index stat data depends on the inode of the replayed worktree, so compare
// index entries and flags across replays and raw indexes across read-only calls.
fn files(dir: &Path) -> Vec<(std::path::PathBuf, u32, Vec<u8>)> {
    let mut result = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap() == ".git"
            || (path.file_name().unwrap() == "gitdir"
                && dir.file_name().is_some_and(|name| name == ".overgit"))
        {
            continue;
        }
        let meta = fs::symlink_metadata(&path).unwrap();
        let data = if meta.is_symlink() {
            fs::read_link(&path)
                .unwrap()
                .as_os_str()
                .as_bytes()
                .to_vec()
        } else if meta.is_dir() {
            result.extend(files(&path));
            Vec::new()
        } else {
            fs::read(&path).unwrap()
        };
        result.push((path, meta.permissions().mode(), data));
    }
    result.sort();
    result
}

fn snapshot(repo: &Sandbox, out: &mut Observation) -> Vec<(std::path::PathBuf, u32, Vec<u8>)> {
    let mut result = files(&repo.root);
    let backups = repo.root.join(".overgit/local/backups");
    if let Ok(entries) = fs::read_dir(backups) {
        for entry in entries {
            let path = entry.unwrap().path();
            let id = path.file_name().unwrap().to_str().unwrap();
            assert!(id.starts_with("rescue-"));
            let label = format!("rescue({})", fs::read_to_string(path.join("path")).unwrap());
            let stderr = String::from_utf8(std::mem::take(&mut out.stderr)).unwrap();
            out.stderr = stderr.replace(id, &label).into_bytes();
            for (p, _, _) in &mut result {
                if let Ok(rest) = p.strip_prefix(&path) {
                    *p = path.with_file_name(&label).join(rest);
                }
            }
        }
    }
    for (p, _, data) in &mut result {
        let field = match p.file_name().and_then(|v| v.to_str()) {
            Some("detached.json") => "started_unix_secs",
            Some("recovery.json") => "timestamp_unix",
            _ => continue,
        };
        let mut value: serde_json::Value = serde_json::from_slice(data).unwrap();
        assert!(value[field].is_u64());
        value[field] = 0.into();
        *data = serde_json::to_vec(&value).unwrap();
    }
    result.sort();
    result
}

fn read_pair(repo: &Sandbox, old: &str, args: &[&str]) -> Observation {
    let before = repo.metadata();
    let expected = observe(repo, old, args);
    assert_eq!(repo.metadata(), before, "baseline wrote during {args:?}");
    assert_eq!(observe(repo, OVERGIT, args), expected, "{args:?}");
    assert_eq!(repo.metadata(), before, "candidate wrote during {args:?}");
    expected
}

#[test]
#[ignore = "requires the original executable for differential replay"]
fn replay_workflow() {
    let old = original();
    let repo = Sandbox::new(&[
        ("a", b"base a\n"),
        ("hidden", b"hide me\n"),
        ("base", b"original"),
    ]);
    let template = repo.temporary.path().join("seed");
    fs::rename(&repo.root, &template).unwrap();
    let mut expected = Vec::new();
    for cli in [&old, OVERGIT] {
        checked(
            support::command("cp", repo.temporary.path())
                .arg("-R")
                .arg(&template)
                .arg(&repo.root),
            0,
        );
        let mut outcomes = Vec::new();
        repo.write("a", b"my a\n");
        repo.write("private", b"\0private\xff\n");
        repo.chmod("private", 0o755);
        symlink("base", repo.root.join("link")).unwrap();
        for (args, code) in [
            (&["init"][..], 0),
            (&["add", "a", "private", "link"], 0),
            (&["commit", "--no-all", "-m", "owned"], 0),
            (&["rm", "hidden"], 0),
            (&["commit", "--no-all", "-m", "hide"], 0),
            (&["which", "--porcelain", "hidden", "base"], 1),
            (&["sync", "-n"], 0),
            (&["attach", "-n"], 0),
            (&["detach"], 0),
            (&["attach"], 0),
            (&["status", "--porcelain"], 0),
            (&["doctor", "--porcelain"], 0),
            (&["add", ".git/config"], 1),
            (&["restore", "--keep-file", "private"], 0),
        ] {
            let mut out = observe(&repo, cli, args);
            assert_eq!(out.code, Some(code), "{args:?}: {out:?}");
            let state = snapshot(&repo, &mut out);
            outcomes.push((
                out,
                state,
                repo.ownership_state(),
                repo.git("ls-files --stage -z"),
                repo.overlay("ls-files -v -z"),
                repo.git("show-ref"),
                repo.overlay("show-ref"),
                repo.read(".git/info/exclude"),
            ));
        }
        if expected.is_empty() {
            expected = outcomes;
        } else {
            assert_eq!(expected, outcomes);
        }
        fs::remove_dir_all(&repo.root).unwrap();
    }
}

#[test]
#[ignore = "requires the original executable for differential replay"]
fn unusual_git_states() {
    let old = original();
    let repo = Sandbox::new(&[
        ("a", b"base\n"),
        ("dir/file", b"file\n"),
        ("crlf", b"base\n"),
        (".gitattributes", b"crlf text eol=crlf\n"),
    ])
    .initialized();
    repo.write("a", b"override\0\xff\n");
    repo.write("crlf", b"other text\r\n");
    repo.write("dir/é\t[]", b"non-ascii");
    repo.write("large", &vec![b'\n'; 9 * 1024 * 1024]);
    symlink("a", repo.root.join("link")).unwrap();
    for i in 0..16 {
        repo.write(&format!("bulk/{i:02}"), b"owned\n");
    }
    checked(
        repo.command(&old)
            .args(["add", "a", "bulk", "crlf", "dir/é\t[]", "large", "link"]),
        0,
    );
    checked(
        repo.command(&old)
            .args(["commit", "--no-all", "-m", "owned"]),
        0,
    );
    let oid = repo.git("rev-parse HEAD:a");
    let mut record = b"100644 ".to_vec();
    record.extend_from_slice(oid.trim_ascii_end());
    record.extend_from_slice(b" 0\tother-\xff\0");
    assert!(
        support::with_input(
            repo.command("git")
                .args(["update-index", "-z", "--index-info"]),
            &record
        )
        .status
        .success()
    );
    for change in ["loose", "packed", "split", "dirty", "missing", "unmerged"] {
        match change {
            "packed" => {
                repo.overlay("gc --prune=now");
            }
            "split" => {
                repo.overlay("update-index --split-index");
            }
            "dirty" => {
                repo.write("a", b"local unstaged");
            }
            "missing" => {
                fs::remove_file(repo.root.join("link")).unwrap();
            }
            "unmerged" => {
                let oid = String::from_utf8(repo.overlay("rev-parse :a")).unwrap();
                repo.overlay_input(
                    &["update-index", "--index-info"],
                    format!("100644 {} 2\tunrelated\n", oid.trim()).as_bytes(),
                );
            }
            _ => {}
        }
        for args in [
            &["status", "--porcelain"][..],
            &["doctor", "--porcelain"],
            &["attach", "-n"],
            &["sync", "-n"],
            &["sync", "-n", "--only", "a"],
            &["which", "dir/é\t[]", "other"],
        ] {
            read_pair(&repo, &old, args);
        }
    }
}

const AT_FLAGS: &str = r#"
case " $* " in
  *" ls-files -v -z "*)
    if [ ! -e "$MARKER" ]; then
      touch "$MARKER"
      export GIT_DIR="$PWD/.overgit/gitdir" GIT_WORK_TREE="$PWD"
      case "$CHANGE" in
        index) "$REAL_GIT" update-index --cacheinfo "100644,$NEW,z" || exit $? ;;
        replace) "$REAL_GIT" replace "$OLD" "$NEW" || exit $? ;;
        packed) "$REAL_GIT" replace "$OLD" "$NEW" && "$REAL_GIT" pack-refs --all --prune || exit $? ;;
      esac
      unset GIT_DIR GIT_WORK_TREE
    fi ;;
esac
"#;

fn changed_during_preview(cli: &str, change: &str) -> Observation {
    let repo = Sandbox::new(&[]).initialized();
    repo.write("a", b"first");
    repo.write("z", b"last");
    repo.write("b", b"second");
    repo.write("c", b"third");
    for i in 0..16 {
        repo.write(&format!("batch/{i}"), b"small");
    }
    repo.run("add a b c z batch");
    repo.run("commit --no-all -m owned");
    let old = String::from_utf8(repo.overlay("rev-parse :z")).unwrap();
    let new = String::from_utf8(
        repo.overlay_input(&["hash-object", "-w", "--stdin"], b"concurrent bytes"),
    )
    .unwrap();
    let marker = repo.temporary.path().join("changed");
    let out = with_git_wrapper(repo.command(cli), repo.temporary.path(), AT_FLAGS)
        .args(["attach", "--dry-run"])
        .env("OLD", old.trim())
        .env("NEW", new.trim())
        .env("CHANGE", change)
        .env("MARKER", &marker)
        .output()
        .unwrap();
    assert!(marker.exists());
    assert_eq!(repo.overlay("show :z"), b"concurrent bytes");
    repo.assert_file("z", b"last");
    out.into()
}

#[test]
fn preview_observes_native_git_changes_after_validation() {
    for change in ["index", "replace", "packed"] {
        let out = changed_during_preview(OVERGIT, change);
        assert_eq!(out.code, Some(4), "{change}: {out:?}");
        assert_eq!(out.stdout, b"would apply \"z\"\n", "{change}");
    }
}

#[test]
#[ignore = "requires the original executable for differential replay"]
fn concurrent_differential() {
    for change in ["index", "replace", "packed"] {
        let expected = changed_during_preview(&original(), change);
        assert_eq!(expected.code, Some(4), "{change}");
        assert_eq!(
            changed_during_preview(OVERGIT, change),
            expected,
            "{change}"
        );
    }
}

#[test]
#[ignore = "requires the original executable for differential replay"]
fn status_observes_a_replacement_created_by_a_smudge_filter() {
    let old = original();
    let repo = Sandbox::new(&[("a", b"base a\n"), ("b", b"base b\n")]).initialized();
    repo.write("a", b"private a\n");
    repo.write("b", b"private b\n");
    repo.run("add a b");
    repo.run("commit --no-all -m owned");
    let oid = String::from_utf8(repo.overlay("rev-parse :b")).unwrap();
    let new =
        String::from_utf8(repo.overlay_input(&["hash-object", "-w", "--stdin"], b"replacement\n"))
            .unwrap();
    let reference = format!("refs/replace/{}", oid.trim());
    repo.write(".git/info/attributes", b"b filter=replace-overlay\n");
    repo.write(
        ".git/replacing-smudge",
        format!(
            "set -eu\ngit --git-dir=.overgit/gitdir update-ref {reference} {}\ncat\n",
            new.trim()
        )
        .as_bytes(),
    );
    repo.git("config filter.replace-overlay.smudge 'sh .git/replacing-smudge'");
    repo.git("config filter.replace-overlay.required true");
    let mut before = None;
    for cli in [&old, OVERGIT] {
        let out = observe(&repo, cli, &["status", "--porcelain"]);
        assert_eq!(out.code, Some(0), "{out:?}");
        assert_eq!(repo.overlay("show :b"), b"replacement\n");
        repo.assert_file("b", b"private b\n");
        if let Some(first) = &before {
            assert_eq!(first, &out);
        }
        before = Some(out);
        repo.overlay(&["update-ref", "-d", &reference]);
    }
}

fn attached_additions() -> Sandbox {
    let repo = Sandbox::new(&[]).initialized();
    for i in 0..20 {
        repo.write(&format!("owned/f{i:02}"), format!("saved {i}\n").as_bytes());
    }
    repo.run("add owned");
    repo.run("commit --no-all -m owned");
    repo
}

#[test]
#[ignore = "requires the original executable for differential replay"]
fn apply_repairs_and_rescues_after_a_clean_prefix() {
    let old = original();
    let repo = attached_additions();
    repo.write("owned/f17", b"private edit\0\xff");
    fs::remove_file(repo.root.join("owned/f18")).unwrap();
    symlink("f19", repo.root.join("owned/f18")).unwrap();
    repo.chmod("owned/f19", 0o755);
    repo.overlay("gc --prune=now");
    repo.overlay("update-index --split-index");
    let seed = repo.temporary.path().join("seed");
    fs::rename(&repo.root, &seed).unwrap();
    let mut reference = None;
    for cli in [&old, OVERGIT] {
        checked(
            support::command("cp", repo.temporary.path())
                .arg("-R")
                .arg(&seed)
                .arg(&repo.root),
            0,
        );
        let mut out = observe(&repo, cli, &["attach"]);
        assert_eq!(out.code, Some(0), "{out:?}");
        for i in 17..20 {
            repo.assert_file(&format!("owned/f{i:02}"), format!("saved {i}\n").as_bytes());
        }
        repo.assert_backups(&[b"private edit\0\xff"]);
        let state = snapshot(&repo, &mut out);
        let observed = (
            out,
            state,
            repo.ownership_state(),
            repo.git("ls-files --stage -z"),
        );
        if let Some(first) = &reference {
            assert_eq!(first, &observed);
        }
        reference = Some(observed);
        fs::remove_dir_all(&repo.root).unwrap();
    }
}

#[test]
fn actual_apply_preserves_a_native_edit_after_file_planning() {
    let repo = attached_additions();
    let before = repo.metadata();
    let out = checked(
        repo.wrapped_cli(
            r#"
case " $* " in *" worktree list --porcelain -z "*) printf late > owned/f19 ;; esac
"#,
        )
        .arg("attach"),
        0,
    );
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
    assert_eq!(repo.metadata(), before);
    repo.assert_file("owned/f19", b"late");
    assert!(!repo.root.join(".overgit/local/backups").exists());
}

#[test]
fn transient_full_index_failure_aborts_before_apply_can_overwrite_a_file() {
    let repo = attached_additions();
    repo.write("owned/f19", b"dirty");
    let out = checked(
        repo.wrapped_cli(
            r#"
case " $* " in *" ls-files --stage -z "*)
  if [ -n "${GIT_DIR:-}" ] && [ ! -e "$MARKER" ]; then
    touch "$MARKER"
    cp "$GIT_DIR/config" "$MARKER"
    printf '[invalid\n' >> "$GIT_DIR/config"
    "$REAL_GIT" "$@"; result=$?
    cp "$MARKER" "$GIT_DIR/config"; exit "$result"
  fi ;;
esac
"#,
        )
        .env("MARKER", repo.temporary.path().join("config-copy"))
        .arg("attach"),
        1,
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("config"));
    repo.assert_file("owned/f19", b"dirty");
    assert!(!repo.root.join(".overgit/local/backups").exists());
}

#[test]
#[ignore = "requires the original executable for differential replay"]
fn late_fsmonitor_observations() {
    let old = original();
    let repo = attached_additions();
    repo.write(
        ".overgit/local/monitor",
        br#"#!/bin/sh
echo hit >>.overgit/local/calls
if test "$(wc -l <.overgit/local/calls)" -eq 6; then printf edit > owned/f19; fi
printf 'token\0/\0'
"#,
    );
    repo.chmod(".overgit/local/monitor", 0o755);
    let index = repo.read(".overgit/gitdir/index");
    let mut reference = None;
    for cli in [&old, OVERGIT] {
        let marker = repo.temporary.path().join("enabled");
        repo.write("owned/f19", b"saved 19\n");
        repo.write(".overgit/gitdir/index", &index);
        let enable_monitor = r#"
case " $* " in *" ls-files -v -z "*)
  if [ -z "${GIT_DIR:-}" ] && [ ! -e "$MARKER" ]; then
    touch "$MARKER"
    "$REAL_GIT" --git-dir=.overgit/gitdir config core.fsmonitor "$PWD/.overgit/local/monitor" || exit $?
    "$REAL_GIT" --git-dir=.overgit/gitdir update-index --fsmonitor || exit $?
    : >.overgit/local/calls
  fi ;;
esac
"#;
        let out: Observation =
            with_git_wrapper(repo.command(cli), repo.temporary.path(), enable_monitor)
                .env("MARKER", &marker)
                .args(["attach", "--dry-run"])
                .output()
                .unwrap()
                .into();
        assert_eq!(out.code, Some(4));
        repo.assert_file("owned/f19", b"edit");
        let observation = (out, repo.read(".overgit/local/calls"));
        if let Some(first) = &reference {
            assert_eq!(first, &observation);
        }
        reference = Some(observation);
        repo.overlay("config --unset core.fsmonitor");
        fs::remove_file(marker).unwrap();
    }
}

#[test]
fn removal_from_the_overlay_index_during_validation_preserves_the_working_file() {
    let repo = attached_additions();
    let marker = repo.temporary.path().join("removed");
    let out = checked(
        repo.wrapped_cli(
            r#"
case " $* " in *" ls-files --stage -z "*)
  if [ -z "${GIT_DIR:-}" ] && [ ! -e "$MARKER" ]; then
    touch "$MARKER"
    "$REAL_GIT" --git-dir=.overgit/gitdir update-index --force-remove -- owned/f19 || exit $?
  fi ;;
esac
"#,
        )
        .arg("attach")
        .env("MARKER", &marker),
        1,
    );
    assert!(marker.exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing overlay content"));
    repo.assert_file("owned/f19", b"saved 19\n");
    assert!(!repo.root.join(".overgit/local/backups").exists());
}
