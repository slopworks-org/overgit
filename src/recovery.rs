use crate::{
    RecoveryCommand,
    model::{Entry, Kind, MANIFEST, Snapshot, validate_path},
    mutation,
    repo::{Repo, ensure_not_symlink, read_snapshot},
};
use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

const PREVIEW_BYTES: usize = 256;
const METADATA_LIMIT: u64 = 64 * 1024;

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
enum Format {
    Snapshot,
    Directory,
    PullArchive,
}

impl Format {
    fn name(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Directory => "directory",
            Self::PullArchive => "pull-archive",
        }
    }
}

struct Backup {
    path: PathBuf,
    kind: Format,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    timestamp_unix: u64,
    original_path: String,
    reason: String,
    original_type: String,
    original_mode: String,
    content_location: String,
    #[serde(default)]
    content_bytes: Option<u64>,
    #[serde(default)]
    content_sha256: Option<String>,
}
struct Selected {
    snapshot: Snapshot,
    original: String,
    format: Format,
    metadata_only: bool,
    details: Value,
}
struct Plan {
    destination: String,
    current: Option<Snapshot>,
    changed: bool,
    would_rescue_current: bool,
    owned: bool,
    base_staged_matches: Option<bool>,
    overlay_staged_matches: Option<bool>,
}

pub fn run(repo: &Repo, command: RecoveryCommand) -> Result<i32> {
    command
        .run(repo)
        .map_err(|error| anyhow::anyhow!("{}", format!("{error:#}").escape_default()))
}
fn storage(repo: &Repo) -> Result<PathBuf> {
    let path = repo.local("backups");
    ensure_not_symlink(&path)?;
    Ok(path)
}
fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && !id.contains('/') && !id.contains('\0') && !matches!(id, "." | ".."),
        "recovery ID must be an exact entry name without path separators"
    );
    Ok(())
}
fn entry(repo: &Repo, id: &str) -> Result<Backup> {
    validate_id(id)?;
    let path = storage(repo)?.join(id);
    ensure_not_symlink(&path)?;
    ensure!(
        fs::symlink_metadata(&path)?.is_dir(),
        "selected recovery entry is not a directory"
    );
    Ok(Backup {
        kind: format(&path)?,
        path,
    })
}
fn plain(path: &Path, limit: Option<u64>) -> Result<Vec<u8>> {
    ensure_not_symlink(path)?;
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_file(),
        "expected an ordinary recovery file at {}",
        path.display()
    );
    if let Some(limit) = limit {
        ensure!(
            metadata.len() <= limit,
            "recovery metadata exceeds {limit} bytes"
        );
    }
    Ok(fs::read(path)?)
}
enum ContentKind {
    Absent,
    File,
    Directory,
}

fn expected_entry(path: &Path, directory: bool) -> Result<bool> {
    let Some(metadata) = crate::repo::optional(fs::symlink_metadata(path))? else {
        return Ok(false);
    };
    ensure!(
        !metadata.is_symlink(),
        "recovery metadata symlink at {}",
        path.display()
    );
    let matches = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    ensure!(
        matches,
        "unexpected file type at recovery path {}",
        path.display()
    );
    Ok(true)
}

fn content_entry(path: &Path) -> Result<ContentKind> {
    let Some(metadata) = crate::repo::optional(fs::symlink_metadata(path))? else {
        return Ok(ContentKind::Absent);
    };
    ensure!(
        !metadata.is_symlink(),
        "recovery metadata symlink at {}",
        path.display()
    );
    if metadata.is_file() {
        Ok(ContentKind::File)
    } else if metadata.is_dir() {
        Ok(ContentKind::Directory)
    } else {
        bail!("unexpected file type at recovery path {}", path.display());
    }
}

fn format(path: &Path) -> Result<Format> {
    let snapshot_json = expected_entry(&path.join("snapshot.json"), false)?;
    let recovery_json = expected_entry(&path.join("recovery.json"), false)?;
    let path_file = expected_entry(&path.join("path"), false)?;
    let session_json = expected_entry(&path.join("session.json"), false)?;
    let tree = expected_entry(&path.join("tree"), true)?;
    let content = content_entry(&path.join("content"))?;
    let content_file = matches!(content, ContentKind::File);
    let content_dir = matches!(content, ContentKind::Directory);
    let is_snapshot = (snapshot_json || (recovery_json && content_file))
        && !content_dir
        && !tree
        && !session_json;
    let is_directory = !snapshot_json && content_dir && !tree && !session_json;
    let is_pull =
        !snapshot_json && !recovery_json && !content_file && !content_dir && !path_file && tree;
    let (kind, required, message) = match (is_snapshot, is_directory, is_pull) {
        (true, false, false) => (
            Format::Snapshot,
            content_file,
            "snapshot content is missing or not an ordinary file",
        ),
        (false, true, false) => (
            Format::Directory,
            path_file,
            "directory recovery path is missing",
        ),
        (false, false, true) => (
            Format::PullArchive,
            session_json,
            "archived pull session is missing",
        ),
        _ => bail!(
            "ambiguous, unsupported or incomplete recovery entry; preserve it for manual inspection"
        ),
    };
    ensure!(required, "{message}");
    Ok(kind)
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_snapshot_metadata(meta: &Metadata, has_snapshot_json: bool) -> Result<()> {
    let expected_type = match meta.original_mode.as_str() {
        "100644" | "100755" => "file",
        "120000" => "symlink",
        _ => bail!("unsupported file mode {}", meta.original_mode),
    };
    ensure!(
        meta.original_type == expected_type,
        "snapshot type or mode disagrees with recovery metadata"
    );
    if !has_snapshot_json {
        ensure!(
            meta.content_bytes.is_some() && meta.content_sha256.is_some(),
            "snapshot backup is missing content integrity metadata"
        );
    }
    if let Some(expected) = &meta.content_sha256 {
        ensure!(
            is_valid_sha256_hex(expected),
            "recovery metadata has invalid content checksum"
        );
    }
    Ok(())
}

fn directory_metadata(path: &Path) -> Result<Metadata> {
    let meta = metadata(path)?;
    ensure!(
        meta.original_type == "directory",
        "saved obstruction is not a directory"
    );
    ensure!(
        meta.content_bytes.is_none() && meta.content_sha256.is_none(),
        "directory recovery metadata must not carry file content integrity fields"
    );
    Ok(meta)
}

fn metadata(path: &Path) -> Result<Metadata> {
    let value: Metadata =
        serde_json::from_slice(&plain(&path.join("recovery.json"), Some(METADATA_LIMIT))?)?;
    let recorded = String::from_utf8(plain(&path.join("path"), Some(METADATA_LIMIT))?)?;
    ensure!(
        recorded == value.original_path,
        "recorded original paths disagree"
    );
    ensure!(
        value.content_location == "content",
        "unexpected recovery content location"
    );
    Ok(value)
}
fn metadata_label(path: &str) -> bool {
    validate_path(path).is_err()
        || matches!(
            path,
            "overlay index before rollback"
                | "detach marker before rollback"
                | "invalid indexed manifest"
        )
        || path.starts_with("sharedindex.")
}
impl Backup {
    fn archive(&self) -> Result<(PathBuf, Option<String>, Value)> {
        if matches!(self.kind, Format::Directory) {
            let meta = directory_metadata(&self.path)?;
            let details = json!({"mode":meta.original_mode,"timestamp_unix":meta.timestamp_unix,"reason":meta.reason});
            Ok((self.path.join("content"), Some(meta.original_path), details))
        } else {
            Ok((self.path.join("tree"), None, Value::Null))
        }
    }
    fn select(&self, relative: Option<&str>) -> Result<Selected> {
        let (original, snapshot, details) = if matches!(self.kind, Format::Snapshot) {
            ensure!(relative.is_none(), "snapshot entries do not accept --path");
            let meta = metadata(&self.path)?;
            let has_snapshot_json = expected_entry(&self.path.join("snapshot.json"), false)?;
            validate_snapshot_metadata(&meta, has_snapshot_json)?;
            let content = plain(&self.path.join("content"), None)?;
            if let Some(expected) = meta.content_bytes {
                ensure!(
                    content.len() as u64 == expected,
                    "content byte length disagrees with recovery metadata"
                );
            }
            if let Some(expected) = &meta.content_sha256 {
                ensure!(
                    crate::repo::sha256_hex(&content) == *expected,
                    "content checksum disagrees with recovery metadata"
                );
            }
            let snapshot = if has_snapshot_json {
                let snapshot: Snapshot =
                    serde_json::from_slice(&plain(&self.path.join("snapshot.json"), None)?)?;
                snapshot.validate()?;
                ensure!(
                    snapshot.data == content,
                    "snapshot and content bytes disagree"
                );
                ensure!(
                    meta.original_type == snapshot.file_type()
                        && meta.original_mode == snapshot.mode,
                    "snapshot type or mode disagrees with recovery metadata"
                );
                snapshot
            } else {
                let snapshot = Snapshot {
                    mode: meta.original_mode.clone(),
                    data: content,
                };
                snapshot.validate()?;
                ensure!(
                    meta.original_type == snapshot.file_type(),
                    "snapshot type disagrees with recovery metadata"
                );
                snapshot
            };
            (
                meta.original_path,
                snapshot,
                json!({"timestamp_unix":meta.timestamp_unix,"reason":meta.reason}),
            )
        } else {
            let relative = relative.context("select a file or symlink leaf with --path; whole archives are not restored automatically")?;
            if relative == MANIFEST {
                ensure!(
                    matches!(self.kind, Format::PullArchive),
                    "reserved archive path"
                );
            } else {
                validate_path(relative)?;
            }
            let (root, prefix, _) = self.archive()?;
            let leaf = root.join(relative);
            ensure_not_symlink(leaf.parent().context("archive leaf has no parent")?)?;
            let snapshot = read_snapshot(&leaf)?.context("selected archive leaf is missing")?;
            snapshot.validate()?;
            let original =
                prefix.map_or_else(|| relative.into(), |dir| format!("{dir}/{relative}"));
            (original, snapshot, Value::Null)
        };
        Ok(Selected {
            metadata_only: metadata_label(&original),
            original,
            snapshot,
            details,
            format: self.kind,
        })
    }
}
pub(crate) fn list(repo: &Repo, porcelain: bool) -> Result<i32> {
    let directory = storage(repo)?;
    let mut items = Vec::new();
    for item in crate::repo::optional(fs::read_dir(directory))?
        .into_iter()
        .flatten()
    {
        let item = item?;
        let name = item.file_name();
        let id = name.to_string_lossy().into_owned();
        let description = if name.to_str().is_none() {
            Err(anyhow::anyhow!(
                "non-UTF-8 recovery IDs require manual inspection"
            ))
        } else {
            entry(repo, &id).map(|backup| backup.kind)
        };
        items.push(match description {
            Ok(kind) => json!({"id":id,"format":kind,"error":null}),
            Err(error) => json!({"id":id,"format":"unsupported","error":format!("{error:#}")}),
        });
    }
    items.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let report = json!({"version":1,"location":".overgit/local/backups","entries":items,"note":"entry formats only; payloads have not been validated"});
    if porcelain {
        output(&report)?;
    } else {
        for item in &items {
            crate::say!(
                "{}  {}{}",
                escaped(item["id"].as_str().unwrap_or("?")),
                item["format"].as_str().unwrap_or("?"),
                item["error"]
                    .as_str()
                    .map_or_else(String::new, |error| format!("  {}", escaped(error)))
            );
        }
        if items.is_empty() {
            crate::say!("no local recovery entries");
        }
    }
    Ok(0)
}
pub(crate) fn inspect(
    repo: &Repo,
    id: &str,
    relative: Option<&str>,
    porcelain: bool,
) -> Result<i32> {
    let backup = entry(repo, id)?;
    if relative.is_none() && !matches!(backup.kind, Format::Snapshot) {
        let report = archive_summary(&backup, id)?;
        return show(&report, porcelain);
    }
    let selected = backup.select(relative)?;
    let mut report = selected_report(id, relative, &selected);
    match plan(repo, &selected, None) {
        Ok(plan) => report["restore"] = plan_report(&plan),
        Err(error) => report["restore"] = json!({"eligible":false,"reason":format!("{error:#}")}),
    }
    show(&report, porcelain)
}
fn archive_summary(backup: &Backup, id: &str) -> Result<Value> {
    let (directory, original, details) = backup.archive()?;
    ensure_not_symlink(&directory)?;
    let mut children = Vec::new();
    for child in fs::read_dir(&directory)? {
        let child = child?;
        let kind = child.file_type()?;
        let name = child.file_name().to_string_lossy().into_owned();
        if name == ".git" || name == ".overgit" {
            continue;
        }
        children.push(json!({"name":name,"type":if kind.is_symlink(){"symlink"}else if kind.is_dir(){"directory"}else if kind.is_file(){"file"}else{"special"}}));
    }
    children.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(
        json!({"version":1,"id":id,"format":backup.kind,"original_path":original,"metadata":details,"children":children,"note":"choose --path relative to this tree to inspect or restore one file or symlink; bulk restoration is unsupported"}),
    )
}
fn plan(repo: &Repo, selected: &Selected, destination: Option<&Path>) -> Result<Plan> {
    repo.require_overlay()?;
    repo.assert_idle()?;
    repo.assert_attached()?;
    mutation::assert_clear(repo)?;
    repo.assert_no_sync()?;
    ensure!(
        crate::pull::state_summary(repo)?.is_none(),
        "finish or abort the pending pull before restoring a working file"
    );
    let manifest = repo.manifest()?;
    let destination = if let Some(destination) = destination {
        repo.path(destination)?
    } else {
        ensure!(
            !selected.metadata_only,
            "this recovery entry records metadata or a label; use --to with an ordinary project path to extract it safely"
        );
        repo.safe_path(&selected.original)?;
        selected.original.clone()
    };
    let owned = manifest.entries.contains_key(&destination);
    let whiteout = if let Some(entry) = manifest.entries.get(&destination) {
        entry.kind == Kind::Delete
    } else {
        manifest.is_masked(&destination) && repo.index_file(&destination, false)?.is_some()
    };
    ensure!(
        !whiteout,
        "destination is an overlay whiteout; decide its ownership with existing restore/add commands first, or select another --to path"
    );
    if !owned {
        let mut proposed = manifest.clone();
        proposed
            .entries
            .insert(destination.clone(), Entry::owned(None));
        proposed.validate()?;
    }
    repo.validate_destination_components(&destination)?;
    let current = repo.work(&destination)?;
    let changed = current.as_ref() != Some(&selected.snapshot);
    let would_rescue_current = match &current {
        Some(value) if changed => !repo.is_committed(&destination, value)?,
        _ => false,
    };
    Ok(Plan {
        base_staged_matches: repo
            .indexed(&destination, false)?
            .map(|value| value == selected.snapshot),
        overlay_staged_matches: repo
            .indexed(&destination, true)?
            .map(|value| value == selected.snapshot),
        destination,
        current,
        changed,
        would_rescue_current,
        owned,
    })
}
pub(crate) fn restore(
    repo: &Repo,
    id: &str,
    relative: Option<&str>,
    destination: Option<&Path>,
    dry_run: bool,
    porcelain: bool,
) -> Result<i32> {
    let _lock = if dry_run { None } else { Some(repo.lock()?) };
    let selected = entry(repo, id)?.select(relative)?;
    let plan = plan(repo, &selected, destination)?;
    let paths = [plan.destination.clone()];
    if plan.changed {
        if dry_run {
            mutation::preflight(repo, &paths)?;
        } else {
            mutation::run(repo, &paths, || {
                repo.replace(&plan.destination, Some(&selected.snapshot), None, false)
            })?;
        }
    }
    let mut report = selected_report(id, relative, &selected);
    report["restore"] = plan_report(&plan);
    report["dry_run"] = dry_run.into();
    report["result"] = if !plan.changed {
        "unchanged"
    } else if dry_run {
        "would-restore"
    } else {
        "restored"
    }
    .into();
    show(&report, porcelain)?;
    Ok(if dry_run && plan.changed { 4 } else { 0 })
}
struct PruneCandidate {
    id: String,
    path: PathBuf,
    format: Format,
    timestamp_unix: u64,
    bytes: u64,
}

struct SkippedEntry {
    id: String,
    error: String,
}

pub(crate) fn prune(
    repo: &Repo,
    ids: &[String],
    older_than: Option<&str>,
    keep_last: Option<usize>,
    all: bool,
    dry_run: bool,
    porcelain: bool,
) -> Result<i32> {
    let older_than_secs = older_than.map(parse_duration).transpose()?;
    let _lock = (!dry_run).then(|| repo.lock()).transpose()?;
    repo.require_overlay()?;
    mutation::assert_clear(repo)?;
    repo.assert_no_sync()?;
    ensure!(
        crate::pull::state_summary(repo)?.is_none(),
        "finish or abort the pending pull before pruning recovery entries"
    );
    let directory = storage(repo)?;

    let mut requested = Vec::new();
    let mut seen = BTreeSet::new();
    for id in ids {
        validate_id(id)?;
        if seen.insert(id.as_str()) {
            requested.push(id.as_str());
        }
    }

    let (recognized, skipped) = inventory_backups(repo, &directory)?;
    let (deleted, kept_count) = if requested.is_empty() {
        select_bulk_prune(recognized, older_than_secs, keep_last, all)?
    } else {
        select_by_id(&requested, recognized, &skipped)?
    };
    let reclaimed_bytes = deleted
        .iter()
        .fold(0u64, |acc, item| acc.saturating_add(item.bytes));

    if !dry_run {
        delete_prune_candidates(&deleted)?;
    }

    report_prune(
        &deleted,
        kept_count,
        &skipped,
        reclaimed_bytes,
        dry_run,
        porcelain,
    )?;
    Ok(if dry_run && !deleted.is_empty() { 4 } else { 0 })
}

fn inventory_backups(
    repo: &Repo,
    directory: &Path,
) -> Result<(Vec<PruneCandidate>, Vec<SkippedEntry>)> {
    let mut recognized = Vec::new();
    let mut skipped = Vec::new();
    for item in crate::repo::optional(fs::read_dir(directory))?
        .into_iter()
        .flatten()
    {
        let item = item?;
        let name = item.file_name();
        let id = name.to_string_lossy().into_owned();
        if name.to_str().is_none() {
            skipped.push(SkippedEntry {
                id,
                error: "non-UTF-8 recovery IDs require manual inspection".into(),
            });
            continue;
        }
        match inspect_prune_candidate(repo, &id) {
            Ok(candidate) => recognized.push(candidate),
            Err(error) => skipped.push(SkippedEntry {
                id,
                error: format!("{error:#}"),
            }),
        }
    }
    skipped.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((recognized, skipped))
}

fn select_by_id(
    requested: &[&str],
    mut recognized: Vec<PruneCandidate>,
    skipped: &[SkippedEntry],
) -> Result<(Vec<PruneCandidate>, usize)> {
    let mut deleted = Vec::with_capacity(requested.len());
    for &id in requested {
        if let Some(entry) = skipped.iter().find(|entry| entry.id == id) {
            bail!("{}", entry.error);
        }
        let Some(pos) = recognized.iter().position(|entry| entry.id == id) else {
            bail!("recovery entry {id:?} was not found");
        };
        deleted.push(recognized.remove(pos));
    }
    Ok((deleted, recognized.len()))
}

fn select_bulk_prune(
    mut recognized: Vec<PruneCandidate>,
    older_than_secs: Option<u64>,
    keep_last: Option<usize>,
    all: bool,
) -> Result<(Vec<PruneCandidate>, usize)> {
    let now = crate::repo::unix_seconds()?;
    recognized.sort_by(|a, b| {
        b.timestamp_unix
            .cmp(&a.timestamp_unix)
            .then_with(|| b.id.cmp(&a.id))
    });
    let mut deleted = Vec::new();
    let mut kept_count = 0usize;
    for (index, candidate) in recognized.into_iter().enumerate() {
        let selected = all
            || (keep_last.is_none_or(|count| index >= count)
                && older_than_secs
                    .is_none_or(|secs| now.saturating_sub(candidate.timestamp_unix) > secs));
        if selected {
            deleted.push(candidate);
        } else {
            kept_count += 1;
        }
    }
    deleted.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((deleted, kept_count))
}

fn delete_prune_candidates(deleted: &[PruneCandidate]) -> Result<()> {
    for candidate in deleted {
        ensure_not_symlink(&candidate.path)?;
        ensure!(
            fs::symlink_metadata(&candidate.path)?.is_dir(),
            "selected recovery entry is not a directory"
        );
        fs::remove_dir_all(&candidate.path)?;
    }
    Ok(())
}

fn report_prune(
    deleted: &[PruneCandidate],
    kept_count: usize,
    skipped: &[SkippedEntry],
    reclaimed_bytes: u64,
    dry_run: bool,
    porcelain: bool,
) -> Result<()> {
    let result = if deleted.is_empty() {
        "unchanged"
    } else if dry_run {
        "would-prune"
    } else {
        "pruned"
    };
    let report = json!({
        "version": 1,
        "location": ".overgit/local/backups",
        "dry_run": dry_run,
        "result": result,
        "deleted": deleted.iter().map(|entry| json!({
            "id": entry.id,
            "format": entry.format,
            "timestamp_unix": entry.timestamp_unix,
            "bytes": entry.bytes,
        })).collect::<Vec<_>>(),
        "kept_count": kept_count,
        "skipped": skipped.iter().map(|entry| json!({
            "id": entry.id,
            "error": entry.error,
        })).collect::<Vec<_>>(),
        "reclaimed_bytes": reclaimed_bytes,
    });
    if porcelain {
        return output(&report);
    }
    if deleted.is_empty() {
        crate::say!("no matching local recovery entries");
    } else {
        let verb = if dry_run { "would delete" } else { "deleted" };
        for entry in deleted {
            crate::say!(
                "{verb} {} ({}, {})",
                escaped(&entry.id),
                entry.format.name(),
                human_bytes(entry.bytes)
            );
        }
        crate::say!(
            "{} {} recovery {} ({} reclaimed)",
            if dry_run { "would prune" } else { "pruned" },
            deleted.len(),
            if deleted.len() == 1 {
                "entry"
            } else {
                "entries"
            },
            human_bytes(reclaimed_bytes)
        );
    }
    for entry in skipped {
        crate::say!("skipped {} ({})", escaped(&entry.id), escaped(&entry.error));
    }
    Ok(())
}

fn inspect_prune_candidate(repo: &Repo, id: &str) -> Result<PruneCandidate> {
    let backup = entry(repo, id)?;
    let timestamp_unix = entry_timestamp(&backup)?;
    let bytes = entry_bytes(&backup.path)?;
    Ok(PruneCandidate {
        id: id.to_owned(),
        path: backup.path,
        format: backup.kind,
        timestamp_unix,
        bytes,
    })
}

fn entry_timestamp(backup: &Backup) -> Result<u64> {
    match backup.kind {
        Format::Snapshot => {
            let meta = metadata(&backup.path)?;
            let has_snapshot_json = expected_entry(&backup.path.join("snapshot.json"), false)?;
            validate_snapshot_metadata(&meta, has_snapshot_json)?;
            Ok(meta.timestamp_unix)
        }
        Format::Directory => Ok(directory_metadata(&backup.path)?.timestamp_unix),
        Format::PullArchive => {
            #[derive(Deserialize)]
            struct PullSession {
                version: u32,
                started_at_unix: u64,
            }
            let session: PullSession =
                serde_json::from_slice(&plain(&backup.path.join("session.json"), None)?)?;
            ensure!(session.version == 1, "unsupported archived pull version");
            Ok(session.started_at_unix)
        }
    }
}

fn entry_bytes(path: &Path) -> Result<u64> {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let meta = fs::symlink_metadata(&current)?;
        if meta.is_dir() {
            for child in fs::read_dir(&current)? {
                stack.push(child?.path());
            }
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

fn parse_duration(input: &str) -> Result<u64> {
    ensure!(
        !input.is_empty(),
        "duration cannot be empty; use <count><unit> with s, m, h, d, or w"
    );
    let unit = input.chars().last().context("invalid duration")?;
    let digits = &input[..input.len() - unit.len_utf8()];
    ensure!(
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()),
        "invalid duration {input:?}; expected <number><unit> where unit is s, m, h, d, or w"
    );
    let multiplier: u64 = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        'w' => 604_800,
        _ => bail!("unsupported duration unit in {input:?}; expected s, m, h, d, or w"),
    };
    let count: u64 = digits
        .parse()
        .with_context(|| format!("duration {input:?} is out of range"))?;
    count
        .checked_mul(multiplier)
        .with_context(|| format!("duration {input:?} overflows"))
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut unit = 0usize;
    let mut divisor = 1u64;
    while unit + 1 < UNITS.len() && bytes / divisor >= 1024 {
        divisor *= 1024;
        unit += 1;
    }
    let whole = bytes / divisor;
    let tenths = ((bytes % divisor) * 10 + (divisor / 2)) / divisor;
    if tenths == 10 {
        format!("{}.0 {}", whole + 1, UNITS[unit])
    } else {
        format!("{whole}.{tenths} {}", UNITS[unit])
    }
}

fn snapshot_report(snapshot: &Snapshot) -> Value {
    let preview: String = snapshot
        .data
        .iter()
        .take(PREVIEW_BYTES)
        .flat_map(|byte| std::ascii::escape_default(*byte))
        .map(char::from)
        .collect();
    json!({"type":snapshot.file_type(),"mode":snapshot.mode,"bytes":snapshot.data.len(),"preview_escaped":preview,"preview_truncated":snapshot.data.len()>PREVIEW_BYTES})
}
fn selected_report(id: &str, relative: Option<&str>, selected: &Selected) -> Value {
    json!({"version":1,"id":id,"path":relative,"format":selected.format,"original_path":selected.original,"requires_destination":selected.metadata_only,"metadata":selected.details,"saved":snapshot_report(&selected.snapshot)})
}
fn plan_report(plan: &Plan) -> Value {
    json!({"eligible":true,"destination":plan.destination,"would_change":plan.changed,"would_rescue_current":plan.would_rescue_current,"current":plan.current.as_ref().map(snapshot_report),"owned":plan.owned,"base_staged_matches_saved":plan.base_staged_matches,"overlay_staged_matches_saved":plan.overlay_staged_matches,"effect":"working file only; both indexes and ownership remain unchanged","next":if plan.owned{"use add --force and commit if you want to save the restored work in the overlay"}else{"destination is not overlay-owned; base Git may include it until you explicitly choose ownership"}})
}
fn escaped(text: &str) -> String {
    text.escape_default().to_string()
}
fn output(report: &Value) -> Result<()> {
    // Encode non-ASCII characters too, so machine output is safe on a terminal even
    // for hostile filenames or Unicode direction controls. Preview bytes are escaped.
    let encoded = serde_json::to_string_pretty(report)?;
    let mut stdout = io::stdout().lock();
    for character in encoded.chars() {
        if character <= '~' {
            write!(stdout, "{character}")?;
        } else {
            let mut units = [0; 2];
            for unit in character.encode_utf16(&mut units) {
                write!(stdout, "\\u{unit:04x}")?;
            }
        }
    }
    writeln!(stdout)?;
    Ok(())
}
fn show(report: &Value, porcelain: bool) -> Result<i32> {
    if porcelain || !crate::QUIET.load(std::sync::atomic::Ordering::Relaxed) {
        output(report)?;
    }
    Ok(0)
}
