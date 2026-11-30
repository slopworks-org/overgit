use crate::{
    doctor::{Problem, Severity},
    git,
    model::{Kind, Manifest},
    ops,
    repo::Repo,
};
use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    io::{self, Write as _},
    path::PathBuf,
};

pub fn list(repo: &Repo, kind: Option<&str>, porcelain: bool) -> Result<i32> {
    let manifest = repo.manifest()?;
    let mut out = io::stdout().lock();
    let files = manifest
        .entries
        .iter()
        .map(|(path, entry)| (path, entry.kind.name()));
    let dirs = manifest.opaque.iter().map(|dir| (dir, "opaque"));
    let patterns = manifest.patterns.iter().map(|pattern| (pattern, "pattern"));
    for (path, name) in files.chain(dirs).chain(patterns) {
        if kind.is_some_and(|kind| name != kind) {
            continue;
        }
        if porcelain {
            write!(out, "{name}\t{path}\0")?;
        } else {
            crate::say!("{name:<8} {path:?}");
        }
    }
    Ok(0)
}
pub fn which(repo: &Repo, paths: &[PathBuf], porcelain: bool) -> Result<i32> {
    let manifest = repo.manifest()?;
    let repo = &repo.with_layout(repo.managed_files(&manifest)?.keys());
    let index = repo.index(false)?;
    let mut outside = false;
    let mut out = io::stdout().lock();
    for input in paths {
        let path = repo.path(input)?;
        let (owner, kind) = if let Some(entry) = manifest.entries.get(&path) {
            ("overlay", entry.kind.name())
        } else if manifest.opaque.contains(&path)
            || (index.contains_key(&path) && manifest.opaque_directory(&path).is_some())
        {
            ("overlay", "opaque")
        } else if index.contains_key(&path) && manifest.matching_pattern(&path).is_some() {
            ("overlay", "pattern")
        } else {
            outside = true;
            (
                "base",
                if index.contains_key(&path) {
                    "tracked"
                } else {
                    "untracked"
                },
            )
        };
        if porcelain {
            write!(out, "{owner}\t{kind}\t{path}\0")?;
        } else {
            crate::say!("{path:?}  {owner} {kind}");
        }
    }
    Ok(i32::from(outside))
}
fn reference(repo: &Repo, overlay: bool, args: &[&str]) -> Result<Option<String>> {
    let mut cmd = repo.command(overlay);
    let output = git::output(cmd.args(args), None)?;
    if output.status.success() {
        return Ok(Some(git::text(output.stdout)?));
    }
    ensure!(
        matches!(output.status.code(), Some(1 | 128)),
        "Git reference probe failed with {}",
        output.status
    );
    Ok(None)
}
#[derive(Serialize)]
struct Revision {
    branch: Option<String>,
    head: Option<String>,
    upstream: Option<String>,
    ahead: u64,
    behind: u64,
}
#[derive(Serialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent index and worktree facts in the status porcelain format"
)]
struct Owned {
    path: String,
    kind: Kind,
    staged: bool,
    dirty: bool,
    missing: bool,
    blocked: bool,
    saved: bool,
    upstream: &'static str,
}
#[derive(Serialize)]
struct Change {
    status: String,
    path: String,
    original: Option<String>,
    path_utf8: bool,
    path_bytes: String,
}
fn repository_status(repo: &Repo, overlay: bool) -> Result<Revision> {
    let branch = reference(repo, overlay, &["symbolic-ref", "--short", "-q", "HEAD"])?;
    let head = reference(repo, overlay, &["rev-parse", "--verify", "HEAD"])?;
    let upstream = reference(
        repo,
        overlay,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    )?;
    let (ahead, behind) = if upstream.is_some() && head.is_some() {
        let args = ["rev-list", "--left-right", "--count", "HEAD...@{upstream}"];
        let text = git::text(git::checked(repo.command(overlay).args(args), None)?)?;
        let mut counts = text.split_whitespace();
        (
            counts.next().unwrap_or("0").parse::<u64>()?,
            counts.next().unwrap_or("0").parse::<u64>()?,
        )
    } else {
        (0, 0)
    };
    Ok(Revision {
        branch,
        head,
        upstream,
        ahead,
        behind,
    })
}
fn owned_status(repo: &Repo, manifest: &Manifest) -> Result<Vec<Owned>> {
    let repo = &repo.with_layout(repo.managed_files(manifest)?.keys());
    let overlay_index = repo.index(true)?;
    let staged_bytes = repo.overlay(["diff", "--cached", "--no-renames", "--name-only", "-z"])?;
    let staged: BTreeSet<_> = staged_bytes
        .split(|byte| *byte == 0)
        .filter_map(|path| std::str::from_utf8(path).ok())
        .collect();
    let mut files = Vec::new();
    for (path, entry) in &manifest.entries {
        let base = repo.tree_snapshot(path, false)?;
        let indexed = repo.mounted_file(path, entry.kind)?;
        let work = repo.work(path);
        let blocked = work.is_err();
        let work = work.ok().flatten();
        let upstream = if entry.kind == Kind::Add {
            if base.is_some() { "added" } else { "same" }
        } else if base.is_none() {
            "deleted"
        } else if base == entry.base {
            "same"
        } else {
            "changed"
        };
        files.push(Owned {
            path: path.clone(),
            kind: entry.kind,
            upstream,
            blocked,
            staged: staged.contains(path.as_str()),
            dirty: work != indexed,
            missing: work.is_none() && entry.kind != Kind::Delete,
            saved: overlay_index.contains_key(path),
        });
    }
    Ok(files)
}

fn base_changes(
    repo: &Repo,
    manifest: &Manifest,
    warnings: &mut Vec<String>,
) -> Result<Vec<Change>> {
    let bytes = repo.base(["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
    let mut changes = Vec::new();
    let mut records = git::records(&bytes);
    while let Some(record) = records.next() {
        ensure!(record.len() >= 3, "invalid Git status record");
        let xy = std::str::from_utf8(&record[..2])?;
        let raw_path = &record[3..];
        let path = String::from_utf8_lossy(raw_path);
        let original = if xy.contains(['R', 'C']) {
            Some(
                String::from_utf8_lossy(records.next().context("Git rename has no source record")?)
                    .into_owned(),
            )
        } else {
            None
        };
        let utf8 = str::from_utf8(raw_path);
        if utf8.is_ok_and(|p| {
            manifest.entries.contains_key(p) || (xy != "??" && manifest.is_masked(p))
        }) {
            warnings.push(format!(
                "base can see owned path {path:?} ({xy}); run doctor"
            ));
            continue;
        }
        if path.starts_with(".overgit/") {
            continue;
        }
        changes.push(Change {
            status: xy.into(),
            path: path.into_owned(),
            original,
            path_utf8: utf8.is_ok(),
            path_bytes: STANDARD.encode(raw_path),
        });
    }
    Ok(changes)
}

fn pull_blocked(repo: &Repo, manifest: &Manifest, base: &Revision) -> Result<Vec<String>> {
    if base.behind == 0 {
        return Ok(Vec::new());
    }
    repo.upstream_changes(manifest, "@{upstream}")
}

fn render_header(
    repo: &Repo,
    base: &Revision,
    overlay: &Revision,
    detached: bool,
    detach: Option<&Value>,
    pull: bool,
    syncing: bool,
) {
    let base_branch = base.branch.as_deref().unwrap_or("(detached)");
    let overlay_branch = overlay.branch.as_deref().unwrap_or("(detached)");
    crate::say!("base {base_branch}  overlay {overlay_branch}");
    crate::say!("overlay ahead {} behind {}", overlay.ahead, overlay.behind);
    if detached {
        crate::say!("overlay detached; run attach when base operations are done");
    }
    if let Some(marker) = detach
        && !marker.is_null()
    {
        crate::say!(
            "detach complete {}  started {}  restored {} paths",
            marker["complete"],
            marker["started_unix_secs"],
            marker["restored"].as_array().map_or(0, Vec::len)
        );
    }
    if pull {
        crate::say!("isolated pull pending; use pull --status, --continue or --abort");
    }
    if syncing {
        if crate::sync::is_interrupted(repo) {
            crate::say!("sync was interrupted; run `overgit sync --abort` before retrying");
        } else {
            crate::say!("sync in progress; resolve, then sync --continue or --abort");
        }
    }
}
fn render_files(manifest: &Manifest, files: &[Owned], changes: &[Change], all: bool) {
    for (label, entries) in [
        ("opaque", &manifest.opaque),
        ("pattern", &manifest.patterns),
    ] {
        for path in entries {
            crate::say!("{label:<8} {path:?}");
        }
    }
    for file in files {
        if all
            || file.staged
            || file.dirty
            || file.missing
            || file.blocked
            || file.upstream != "same"
        {
            let index = if file.staged { "S" } else { "." };
            let work = if file.missing {
                "!"
            } else if file.dirty {
                "M"
            } else {
                "."
            };
            crate::say!(
                "{:<8} {index} {work} {:<7} {:?}",
                file.kind.name(),
                file.upstream,
                file.path
            );
        }
    }
    for change in changes {
        crate::say!("base {} {:?}", change.status, change.path);
    }
}
fn render_attention(
    blocked: &[String],
    pending: &[String],
    warnings: &[String],
    problems: &[Problem],
) {
    const MAX_LINES: usize = 10;
    for path in blocked.iter().take(MAX_LINES) {
        crate::say!("base upstream touches owned path {path:?}; detach before pulling");
    }
    if blocked.len() > MAX_LINES {
        crate::say!(
            "... and {} more owned paths touched by base upstream; detach before pulling",
            blocked.len() - MAX_LINES
        );
    }
    for path in pending {
        crate::say!("sync pending {path:?}");
    }
    for warning in warnings {
        crate::say!("warning {warning}");
    }
    for problem in problems {
        if problem.severity == Severity::Info
            && !matches!(problem.code, "opaque-directory" | "delete-pattern")
        {
            let location = problem
                .path
                .as_ref()
                .map_or_else(String::new, |p| format!(" at {p:?}"));
            crate::say!(
                "info {} {}{location}\n  {}",
                problem.code,
                problem.message,
                problem.hint
            );
        }
    }
}
pub fn status(repo: &Repo, short: bool, all: bool, porcelain: bool) -> Result<i32> {
    let inspection = repo.for_inspection();
    let repo = &inspection;
    let manifest = repo.manifest()?;
    let files = owned_status(repo, &manifest)?;
    let base = repository_status(repo, false)?;
    let overlay = repository_status(repo, true)?;
    let mut warnings = Vec::new();
    let problems = match crate::doctor::diagnose(repo) {
        Ok(problems) => problems,
        Err(error) => {
            warnings.push(format!("cannot complete diagnosis ({error:#})"));
            Vec::new()
        }
    };
    warnings.extend(
        problems
            .iter()
            .filter(|problem| {
                problem.severity == crate::doctor::Severity::Warning
                    && problem.code != "base-pull-owned"
            })
            .map(|p| format!("{}{} {}", p.code, p.location(), p.message)),
    );
    let changes = base_changes(repo, &manifest, &mut warnings)?;
    let blocked = pull_blocked(repo, &manifest, &base)?;
    let pending = match crate::sync::pending_paths(repo) {
        Ok(paths) => paths,
        Err(error) => {
            warnings.push(format!("cannot read pending sync ({error})"));
            Vec::new()
        }
    };
    let pull = match crate::pull::state_summary(repo) {
        Ok(state) => state,
        Err(error) => Some(json!({"error":error.to_string()})),
    };
    let detach = if repo.detached() {
        Some(
            crate::repo::read_json(&repo.local("detached.json"))
                .unwrap_or_else(|error| json!({"error":error.to_string()})),
        )
    } else {
        None
    };
    let detached = repo.detached();
    let syncing = repo.local("sync.json").exists();
    if porcelain {
        let report = json!({"version":2, "base":base, "overlay":overlay, "detached":detached,
            "detach":detach, "pull":pull, "sync_in_progress":syncing, "sync_pending":pending,
            "files":files, "opaque":manifest.opaque, "patterns":manifest.patterns, "base_changes":changes,
            "pull_blocked":blocked, "warnings":warnings, "problems":problems});
        crate::print_json(&report)?;
    } else {
        if !short {
            render_header(
                repo,
                &base,
                &overlay,
                detached,
                detach.as_ref(),
                pull.is_some(),
                syncing,
            );
        }
        render_files(&manifest, &files, &changes, all);
        render_attention(&blocked, &pending, &warnings, &problems);
        if !short {
            let owned = files.len() + manifest.opaque.len() + manifest.patterns.len();
            crate::say!(
                "{owned} owned paths; {} base worktrees",
                ops::worktree_roots(repo)?.len()
            );
        }
    }
    Ok(0)
}
