#![cfg(test)]
//! End-to-end release benchmark. Set `OVERGIT_BASELINE` to an absolute binary path.
//! `OVERGIT_CANDIDATE` defaults to this checkout's executable. Set it to the
//! original binary to collect baseline-only timings.
//!
//! ```sh
//! OVERGIT_OWNED=256 OVERGIT_BASE=2048 OVERGIT_SAMPLES=5 \
//!   cargo gc test --release --test performance -- --ignored --nocapture --test-threads=1
//! ```
mod support;

use std::{
    env, fs,
    io::Write as _,
    process::Stdio,
    time::{Duration, Instant},
};
use support::{OVERGIT, Sandbox, checked};

fn count(name: &str, default: usize) -> usize {
    env::var(name).map_or(default, |v| v.parse().unwrap())
}

fn fixture(original: &str, owned: usize, background: usize) -> Sandbox {
    let repo = Sandbox::new(&[]);
    // Let Git finish any automatic repack before a trial copies the fixture.
    // The timed commands still run with their normal Git configuration.
    let setup = |executable: &str| {
        let mut command = repo.command(executable);
        command
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "maintenance.autoDetach")
            .env("GIT_CONFIG_VALUE_0", "false")
            .env("GIT_CONFIG_KEY_1", "gc.autoDetach")
            .env("GIT_CONFIG_VALUE_1", "false");
        command
    };
    for i in 0..background {
        repo.write(&format!("base/{:03}/file{i:06}", i % 64), b"unowned\n");
    }
    for i in (0..owned).step_by(2) {
        repo.write(&name(i), format!("base {i}\n").as_bytes());
    }
    checked(setup("git").args(["add", "--all"]), 0);
    checked(
        setup("git").args(["commit", "--allow-empty", "-m", "fixture"]),
        0,
    );
    checked(setup(original).arg("init"), 0);
    for i in 0..owned {
        repo.write(&name(i), format!("overlay {i}\n").as_bytes());
    }
    checked(setup(original).args(["add", "owned"]), 0);
    checked(
        setup(original).args(["commit", "--no-all", "-m", "fixture"]),
        0,
    );
    repo
}

fn name(i: usize) -> String {
    format!("owned/{:02}/file{i:06}", i % 16)
}

fn timed_output(mut cmd: std::process::Command, label: &str) -> std::process::Output {
    if label == "base piped input" {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"last input bytes")
            .unwrap();
        child.wait_with_output().unwrap()
    } else {
        cmd.output().unwrap()
    }
}

fn compare(
    label: &str,
    samples: usize,
    mut trial: impl FnMut(usize) -> (f64, std::process::Output),
) {
    assert!(samples > 0);
    let mut times = [Vec::new(), Vec::new()];
    for round in 0..=samples {
        let mut reference = None;
        for side in [round % 2, 1 - round % 2] {
            let (elapsed, out) = trial(side);
            let observed = (out.status, out.stdout, out.stderr);
            if let Some(first) = &reference {
                assert_eq!(first, &observed, "{label}");
            } else {
                reference = Some(observed);
            }
            if round > 0 {
                times[side].push(elapsed);
            }
        }
    }
    let [before, after] = times.map(|mut ms| {
        ms.sort_by(f64::total_cmp);
        (
            ms[0],
            f64::midpoint(ms[(samples - 1) / 2], ms[samples / 2]),
            ms[samples - 1],
        )
    });
    eprintln!(
        "{label:16} {before:.2?}  {after:.2?}  {:.2}x (ms, min, median, max)",
        before.1 / after.1
    );
}

fn prepare_case_copy(
    repo: &Sandbox,
    detached_template: &std::path::Path,
    copy: &std::path::Path,
    label: &str,
    missing: Option<usize>,
    first_name: &str,
) {
    let source = if label == "attach" {
        detached_template
    } else {
        &repo.root
    };
    checked(repo.command("cp").arg("-R").arg(source).arg(copy), 0);
    if label == "add one" {
        fs::write(copy.join("extra"), b"additional file\n").unwrap();
    } else if let Some(i) = missing {
        fs::remove_file(copy.join(name(i))).unwrap();
    } else if label == "attach restores flag" {
        checked(
            repo.command("git").current_dir(copy).args([
                "update-index",
                "--no-skip-worktree",
                "--",
                first_name,
            ]),
            0,
        );
        assert_eq!(
            support::git_ok(copy, &["ls-files", "-v", "--", first_name])[0],
            b'H'
        );
    }
}

fn verify_case_copy(copy: &std::path::Path, label: &str, missing: Option<usize>, first_name: &str) {
    if let Some(i) = missing {
        assert_eq!(
            fs::read(copy.join(name(i))).unwrap(),
            format!("overlay {i}\n").as_bytes()
        );
    } else if label == "attach restores flag" {
        assert_eq!(
            support::git_ok(copy, &["ls-files", "-v", "--", first_name])[0],
            b'S'
        );
        assert_eq!(fs::read(copy.join(first_name)).unwrap(), b"overlay 0\n");
    } else if label == "detach" {
        assert!(copy.join(".overgit/local/detached.json").is_file());
        assert_eq!(fs::read(copy.join(first_name)).unwrap(), b"base 0\n");
    } else if label == "attach" {
        assert!(!copy.join(".overgit/local/detached.json").exists());
        assert_eq!(fs::read(copy.join(first_name)).unwrap(), b"overlay 0\n");
    }
}

#[test]
#[ignore = "manual release benchmark using two supplied binaries"]
fn benchmark() {
    let original = env::var("OVERGIT_BASELINE").expect("absolute path to the original binary");
    let candidate = env::var("OVERGIT_CANDIDATE").unwrap_or_else(|_| OVERGIT.to_owned());
    let owned = count("OVERGIT_OWNED", 256);
    let background = count("OVERGIT_BASE", 2048);
    let samples = count("OVERGIT_SAMPLES", 5);
    assert!(owned > 0 && samples > 0);
    let repo = fixture(&original, owned, background);
    let names: Vec<_> = (0..owned).map(name).collect();
    let mut order: Vec<_> = (0..owned).collect();
    order.sort_by_key(|&i| name(i));
    let mut which = vec!["which", "--porcelain"];
    which.extend(names.iter().map(String::as_str));
    let cases = [
        ("process control", vec![]),
        ("native Git", vec!["--version"]),
        ("base --version", vec!["base", "--version"]),
        ("base piped input", vec!["base", "hash-object", "--stdin"]),
        ("list", vec!["list", "--porcelain"]),
        ("which (all)", which),
        ("status", vec!["status", "--porcelain"]),
        ("doctor", vec!["doctor", "--porcelain"]),
        ("attach preview", vec!["attach", "--dry-run"]),
        ("attach clean", vec!["attach"]),
        ("attach missing first", vec!["attach"]),
        ("attach missing middle", vec!["attach"]),
        ("attach missing last", vec!["attach"]),
        ("attach restores flag", vec!["attach"]),
        ("detach", vec!["detach"]),
        ("attach", vec!["attach"]),
        ("sync preview", vec!["sync", "--dry-run"]),
        ("add one", vec!["add", "extra"]),
    ];
    let detached_template = repo.temporary.path().join("detached-template");
    if env::var("OVERGIT_CASE").map_or(true, |case| "attach".contains(&case)) {
        checked(
            repo.command("cp")
                .arg("-R")
                .arg(&repo.root)
                .arg(&detached_template),
            0,
        );
        checked(
            repo.command(&original)
                .current_dir(&detached_template)
                .arg("detach"),
            0,
        );
    }
    eprintln!(
        "owned={owned}, unowned={background}, samples={samples}; milliseconds, warm-up excluded"
    );
    for (label, args) in cases {
        if env::var("OVERGIT_CASE").is_ok_and(|case| !label.contains(&case)) {
            continue;
        }
        let missing = match label {
            "attach missing first" => Some(order[0]),
            "attach missing middle" => Some(order[owned / 2]),
            "attach missing last" => Some(order[owned - 1]),
            _ => None,
        };
        let needs_copy = matches!(
            label,
            "add one" | "attach restores flag" | "detach" | "attach"
        ) || missing.is_some();
        compare(label, samples, |side| {
            let cli = [&original, &candidate][side];
            let executable = match label {
                "process control" => "/usr/bin/true",
                "native Git" => "git",
                _ => cli,
            };
            let mut cmd = repo.command(executable);
            let copy = repo.temporary.path().join("copy");
            if needs_copy {
                prepare_case_copy(&repo, &detached_template, &copy, label, missing, &names[0]);
                cmd.current_dir(&copy);
            }
            cmd.args(&args);
            let start = Instant::now();
            let out = timed_output(cmd, label);
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            assert!(
                out.status.success(),
                "{label}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            if needs_copy {
                verify_case_copy(&copy, label, missing, &names[0]);
                fs::remove_dir_all(&copy).unwrap();
            }
            (elapsed, out)
        });
    }
}

/// Exercise ownership queries in a checkout with unpopulated submodules. Setup uses
/// the index directly so this works offline and does not create child repositories.
#[test]
#[ignore = "manual release benchmark using two supplied binaries"]
fn submodule_queries() {
    use std::fmt::Write as _;
    use support::with_input;
    let original = env::var("OVERGIT_BASELINE").unwrap();
    let candidate = env::var("OVERGIT_CANDIDATE").unwrap_or_else(|_| OVERGIT.to_owned());
    let repo = Sandbox::new(&[]);
    let count_paths = count("OVERGIT_PATHS", 4096);
    let links = count("OVERGIT_LINKS", 512);
    let samples = count("OVERGIT_SAMPLES", 5);
    assert!(count_paths > 0 && samples > 0);
    let paths: Vec<_> = (0..count_paths)
        .map(|i| format!("source/package{:03}/file{i:06}.rs", i % 64))
        .collect();
    for path in &paths {
        repo.write(path, b"source\n");
    }
    repo.git("add source");
    let head = String::from_utf8(repo.git("rev-parse HEAD")).unwrap();
    let mut records = String::new();
    for i in 0..links {
        write!(
            records,
            "160000 {}\tthird-party/module{i:04}\0",
            head.trim()
        )
        .unwrap();
    }
    let update = with_input(
        repo.command("git")
            .args(["update-index", "-z", "--index-info"]),
        records.as_bytes(),
    );
    assert!(update.status.success());
    repo.git("commit --allow-empty -m submodules");
    checked(repo.command(&original).arg("init"), 0);
    compare(
        &format!("which {count_paths} paths, {links} gitlinks"),
        samples,
        |side| {
            let start = Instant::now();
            let out = checked(
                repo.command([&original, &candidate][side])
                    .args(["which", "--porcelain"])
                    .args(&paths),
                1,
            );
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(out.stdout.split_inclusive(|&b| b == 0).count(), count_paths);
            (elapsed, out)
        },
    );
}

#[test]
#[ignore = "manual Git filter lower-bound benchmark"]
fn filter_floor() {
    let old = env::var("OVERGIT_BASELINE").unwrap();
    let candidate = env::var("OVERGIT_CANDIDATE").unwrap_or_else(|_| OVERGIT.to_owned());
    let repo = fixture(&old, 8, 64);
    repo.write(".git/info/attributes", b"owned/** filter=serial\n");
    repo.write(
        ".git/serial-smudge",
        br#"set -eu
mkdir .git/filter-active
trap 'rmdir .git/filter-active' EXIT
sleep 0.05
printf '%s\n' "$1" >>.git/filter-calls
cat
"#,
    );
    repo.git("config filter.serial.smudge 'sh .git/serial-smudge %f'");
    repo.git("config filter.serial.required true");
    let expected: Vec<_> = (0..8).step_by(2).map(name).collect();
    let samples = count("OVERGIT_SAMPLES", 5);
    assert!(samples > 0);
    compare("four serial filters", samples, |side| {
        repo.write(".git/filter-calls", b"");
        let mut cmd = repo.command([&old, &candidate][side]);
        cmd.args(["status", "--porcelain"]);
        let start = Instant::now();
        let out = checked(&mut cmd, 0);
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        let calls = fs::read_to_string(repo.root.join(".git/filter-calls")).unwrap();
        assert_eq!(calls.lines().collect::<Vec<_>>(), expected);
        (elapsed, out)
    });
}

#[test]
#[ignore = "manual Git process trace using two supplied binaries"]
fn apply_git_processes() {
    let old = env::var("OVERGIT_BASELINE").unwrap();
    let candidate = env::var("OVERGIT_CANDIDATE").unwrap_or_else(|_| OVERGIT.to_owned());
    let owned = count("OVERGIT_OWNED", 64);
    let repo = fixture(&old, owned, count("OVERGIT_BASE", 256));
    let mut reference = None;
    for (label, binary) in [("before", &old), ("after", &candidate)] {
        let trace = repo.temporary.path().join(format!("{label}.json"));
        let out = checked(
            repo.command(binary)
                .args(["attach", "--dry-run"])
                .env("GIT_TRACE2_EVENT", &trace),
            0,
        );
        let observed = (out.stdout, out.stderr);
        if let Some(first) = &reference {
            assert_eq!(first, &observed);
        }
        reference = Some(observed);
        let mut calls = std::collections::BTreeMap::new();
        for line in fs::read_to_string(trace).unwrap().lines() {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            if event["event"] == "cmd_name" {
                *calls
                    .entry(event["name"].as_str().unwrap().to_owned())
                    .or_insert(0_u32) += 1;
            }
        }
        assert!(calls.contains_key("cat-file"));
        eprintln!(
            "{label}, {owned} paths, {} Git commands: {calls:?}",
            calls.values().sum::<u32>()
        );
    }
}

#[test]
#[ignore = "manual Git process trace for doctor, detach, and attach using two supplied binaries"]
fn batch_git_processes() {
    let old = env::var("OVERGIT_BASELINE").unwrap();
    let candidate = env::var("OVERGIT_CANDIDATE").unwrap_or_else(|_| OVERGIT.to_owned());
    let owned = count("OVERGIT_OWNED", 64);
    let repo = fixture(&old, owned, count("OVERGIT_BASE", 256));
    for (label, binary) in [("before", &old), ("after", &candidate)] {
        let copy = repo.temporary.path().join(format!("trace-copy-{label}"));
        checked(repo.command("cp").arg("-R").arg(&repo.root).arg(&copy), 0);
        for (cmd_label, args) in [
            ("doctor", &["doctor", "--porcelain"][..]),
            ("detach", &["detach"][..]),
            ("attach", &["attach"][..]),
        ] {
            let trace = repo
                .temporary
                .path()
                .join(format!("{label}-{cmd_label}.json"));
            checked(
                repo.command(binary)
                    .current_dir(&copy)
                    .args(args)
                    .env("GIT_TRACE2_EVENT", &trace),
                0,
            );
            let mut calls = std::collections::BTreeMap::new();
            for line in fs::read_to_string(&trace).unwrap().lines() {
                let event: serde_json::Value = serde_json::from_str(line).unwrap();
                if event["event"] == "cmd_name" {
                    *calls
                        .entry(event["name"].as_str().unwrap().to_owned())
                        .or_insert(0_u32) += 1;
                }
            }
            eprintln!(
                "{label} {cmd_label:6}, {owned} paths, {} Git commands: {calls:?}",
                calls.values().sum::<u32>()
            );
        }
        fs::remove_dir_all(&copy).unwrap();
    }
}
