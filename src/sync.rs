use crate::{
    git,
    model::{Entry, Kind, MANIFEST, Manifest, Snapshot, WorkingFiles, validate_path},
    repo::{Repo, atomic_write},
};
use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Situation {
    Conflict,
    Binary,
    Deleted,
    Collision,
    Whiteout,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    situation: Situation,
    ours: Snapshot,
    upstream: Option<Snapshot>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SharedIndex {
    name: String,
    snapshot: Snapshot,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    #[serde(default)]
    checkout: Option<Checkout>,
    completed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unapplied: bool,
    manifest: Snapshot,
    index: Snapshot,
    indexed: BTreeMap<String, Snapshot>,
    shared_index: Option<SharedIndex>,
    work: WorkingFiles,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    directories: BTreeMap<String, bool>,
    base_flags: BTreeMap<String, git::IndexFlags>,
    pending: BTreeMap<String, Pending>,
}

#[derive(Serialize, Deserialize)]
struct Checkout {
    head: Option<String>,
    reference: String,
}

impl State {
    fn check_checkout(&self, repo: &Repo) -> Result<()> {
        if let Some(checkout) = &self.checkout {
            ensure!(
                repo.head(true)? == checkout.head && repo.overlay_head_ref()? == checkout.reference,
                "overlay HEAD changed during sync; return to the original checkout before recovery"
            );
        }
        Ok(())
    }
}

enum Action {
    None,
    Missing,
    Hide,
    Update(Entry, Option<Snapshot>),
    Pending(Pending, Option<Snapshot>),
    Drop,
}

struct Plan {
    work: WorkingFiles,
    actions: Vec<(String, Action)>,
}

fn read_state(repo: &Repo) -> Result<Option<State>> {
    let path = repo.local("sync.json");
    let Some(data) = crate::repo::optional_bytes(&path)? else {
        return Ok(None);
    };
    let state: State = serde_json::from_slice(&data)
        .context("sync state is corrupt; preserve it before attempting recovery")?;
    ensure!(
        state.version == 2,
        "unsupported sync state version; preserve state and recover it before retrying"
    );
    let manifest = Manifest::parse(&state.manifest.data)?;
    let repo = &repo.with_layout(state.work.keys().chain(manifest.entries.keys()));
    for snapshot in state.indexed.values() {
        snapshot.validate()?;
    }
    if let Some(shared) = &state.shared_index {
        validate_shared_name(&shared.name)?;
        shared.snapshot.validate()?;
    }
    repo.validate_work(&state.work)?;
    for path in state.base_flags.keys() {
        ensure!(
            state.work.contains_key(path),
            "base flags refer to an unrelated path {path:?}"
        );
    }
    for (path, pending) in &state.pending {
        validate_path(path)?;
        ensure!(
            state.work.contains_key(path),
            "sync state is missing its original file for {path:?}"
        );
        pending.ours.validate()?;
        if let Some(upstream) = &pending.upstream {
            upstream.validate()?;
        }
    }
    Ok(Some(state))
}

fn save_state(repo: &Repo, state: &State) -> Result<()> {
    atomic_write(&repo.local("sync.json"), &serde_json::to_vec_pretty(state)?)
}

fn original_state(repo: &Repo, work: WorkingFiles) -> Result<State> {
    let checkout = Checkout {
        head: repo.head(true)?,
        reference: repo.overlay_head_ref()?,
    };
    let manifest = Snapshot::regular(fs::read(repo.root.join(MANIFEST))?);
    Manifest::parse(&manifest.data)?;
    let index_path = repo.index_path(true)?;
    let index = Snapshot::regular(fs::read(&index_path)?);
    let shared_index = shared_index(repo)?;
    let entries = repo.overlay_snapshots(true)?;
    ensure!(
        fs::read(index_path)? == index.data,
        "overlay index changed during snapshot; retry"
    );
    let indexed = entries.collect::<Result<_>>()?;
    Ok(State {
        version: 2,
        checkout: Some(checkout),
        completed: false,
        unapplied: false,
        manifest,
        index,
        indexed,
        shared_index,
        base_flags: base_flags(repo, &work)?,
        directories: crate::mutation::directory_state(repo, work.keys())?,
        work,
        pending: BTreeMap::new(),
    })
}

fn validate_shared_name(name: &str) -> Result<()> {
    let oid = name
        .strip_prefix("sharedindex.")
        .context("invalid shared index name")?;
    ensure!(
        matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid shared index identifier"
    );
    Ok(())
}

fn shared_index(repo: &Repo) -> Result<Option<SharedIndex>> {
    let path = git::text(repo.overlay(["rev-parse", "--shared-index-path"])?)?;
    if path.is_empty() {
        return Ok(None);
    }
    let path = repo.root.join(path);
    let parent = repo
        .index_path(true)?
        .parent()
        .context("index has no parent")?
        .canonicalize()?;
    ensure!(
        path.parent()
            .context("shared index has no parent")?
            .canonicalize()?
            == parent,
        "shared index is outside overlay metadata"
    );
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("invalid shared index path")?
        .to_owned();
    validate_shared_name(&name)?;
    crate::repo::ensure_not_symlink(&path)?;
    Ok(Some(SharedIndex {
        name,
        snapshot: Snapshot::regular(fs::read(path)?),
    }))
}

fn restore_shared_index(repo: &Repo, shared: Option<&SharedIndex>) -> Result<()> {
    let Some(shared) = shared else {
        return Ok(());
    };
    let path = repo
        .index_path(true)?
        .parent()
        .context("index has no parent")?
        .join(&shared.name);
    crate::repo::ensure_not_symlink(&path)?;
    atomic_write(&path, &shared.snapshot.data)
}

fn base_flags(repo: &Repo, work: &WorkingFiles) -> Result<BTreeMap<String, git::IndexFlags>> {
    let bytes = repo.flag_bytes(None)?;
    ensure!(
        git::records(&bytes).all(|row| row.len() >= 2),
        "invalid base flag record"
    );
    Ok(git::flag_records(&bytes)
        .filter(|(p, _)| work.contains_key(*p))
        .map(|(path, tag)| (path.to_owned(), tag.into()))
        .collect())
}

enum Merge {
    Clean(Snapshot),
    Conflict(Snapshot),
    Binary,
}

fn merge(
    repo: &Repo,
    base: &Snapshot,
    ours: &Snapshot,
    theirs: &Snapshot,
    style: &str,
) -> Result<Merge> {
    if ours == theirs || theirs == base {
        return Ok(Merge::Clean(ours.clone()));
    }
    if ours == base {
        return Ok(Merge::Clean(theirs.clone()));
    }
    if ours.mode == "120000"
        || theirs.mode == "120000"
        || base.mode == "120000"
        || [&base.data, &ours.data, &theirs.data]
            .iter()
            .any(|data| data.iter().take(8000).any(|byte| *byte == 0))
    {
        return Ok(Merge::Binary);
    }
    let mode = if ours.mode == base.mode {
        theirs.mode.clone()
    } else {
        ours.mode.clone()
    };
    let directory = tempfile::tempdir()?;
    let files = ["ours", "base", "upstream"].map(|name| directory.path().join(name));
    for (path, snapshot) in files.iter().zip([ours, base, theirs]) {
        fs::write(path, &snapshot.data)?;
    }
    let mut command = git::command(&repo.root);
    command.args([
        "merge-file",
        "-p",
        "-L",
        "overlay",
        "-L",
        "fork point",
        "-L",
        "base",
    ]);
    if style != "merge" {
        command.arg(format!("--{style}"));
    }
    let output = git::output(command.args(files), None)?;
    let code = output
        .status
        .code()
        .context("Git merge-file was interrupted")?;
    ensure!(
        (0..=127).contains(&code),
        "Git merge-file failed\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshot = Snapshot {
        mode,
        data: output.stdout,
    };
    Ok(if code == 0 {
        Merge::Clean(snapshot)
    } else {
        Merge::Conflict(snapshot)
    })
}

fn action(
    repo: &Repo,
    path: &str,
    entry: &Entry,
    work: Option<&Snapshot>,
    style: &str,
) -> Result<Action> {
    let upstream = repo.tree_snapshot(path, false)?;
    if entry.kind == Kind::Delete {
        return Ok(match upstream {
            None => Action::Drop,
            Some(base) if Some(&base) != entry.base.as_ref() || work.is_some() => Action::Update(
                Entry {
                    kind: Kind::Delete,
                    base: Some(base),
                },
                None,
            ),
            Some(_) => Action::None,
        });
    }
    let Some(work) = work else {
        return Ok(Action::Missing);
    };
    // Git may have written the base checkout over a saved overlay.
    let saved = repo.indexed(path, true)?;
    let ours = match saved.as_ref() {
        Some(saved)
            if saved != work
                && (Some(work) == upstream.as_ref()
                    || Some(work) == repo.indexed(path, false)?.as_ref()) =>
        {
            saved
        }
        _ => work,
    };
    if entry.kind == Kind::Replace {
        return Ok(if upstream.is_none() {
            ensure!(
                !path.contains('\n') && !path.ends_with('\r'),
                "added path cannot be represented in Git exclude at {path:?}"
            );
            Action::Update(Entry::owned(None), Some(ours.clone()))
        } else {
            Action::None
        });
    }
    let (situation, markers) = match (&entry.base, upstream.as_ref()) {
        (None, None) => return Ok(Action::None),
        (None, Some(_)) => (Situation::Collision, None),
        (Some(_), None) => (Situation::Deleted, None),
        (Some(fork), Some(theirs)) if fork == theirs => return Ok(Action::None),
        (Some(fork), Some(theirs)) => match merge(repo, fork, ours, theirs, style)? {
            Merge::Clean(value) => return Ok(Action::Update(Entry::owned(upstream), Some(value))),
            Merge::Conflict(value) => (Situation::Conflict, Some(value)),
            Merge::Binary => (Situation::Binary, None),
        },
    };
    Ok(Action::Pending(
        Pending {
            situation,
            ours: ours.clone(),
            upstream,
        },
        markers,
    ))
}

fn plans(repo: &Repo, only: &[String], style: &str) -> Result<Plan> {
    ensure!(
        matches!(style, "merge" | "diff3" | "zdiff3"),
        "invalid conflict style {style:?}"
    );
    let manifest = repo.manifest()?;
    let files = repo.managed_files(&manifest)?;
    let staged = repo.staged_masked_files(&manifest)?;
    let repo = &repo.with_layout(files.keys());
    for path in only {
        ensure!(
            files.contains_key(path) || manifest.opaque.contains(path),
            "overlay does not own {path:?}"
        );
    }
    let skipped = if manifest.has_masks() {
        repo.skipped()?
    } else {
        BTreeSet::new()
    };
    let mut work = WorkingFiles::new();
    let mut actions = Vec::new();
    for path in files.into_keys().filter(|p| selected(&manifest, only, p)) {
        let before = repo.work(&path)?;
        let planned = if let Some(entry) = manifest.entries.get(&path) {
            action(repo, &path, entry, before.as_ref(), style)?
        } else if before.is_some() || !skipped.contains(&path) {
            ensure!(
                !staged.contains(&path),
                "base has staged changes at {path:?}; commit or unstage them before syncing the mask"
            );
            Action::Hide
        } else {
            Action::None
        };
        work.insert(path.clone(), before);
        actions.push((path, planned));
    }
    Ok(Plan { work, actions })
}

fn selected(manifest: &Manifest, only: &[String], path: &str) -> bool {
    only.is_empty()
        || only
            .iter()
            .any(|p| p == path || Some(p.as_str()) == manifest.opaque_directory(path))
}

fn finish(repo: &Repo) -> Result<()> {
    crate::ops::excludes(repo)?;
    fs::remove_file(repo.local("sync.json"))?;
    Ok(())
}

// A checkout with different files can rewrite the index and worktree before Git
// tries to move HEAD. Hold both locks while planning and applying a sync.
struct IndexEdit {
    original: PathBuf,
    scratch: tempfile::NamedTempFile,
    _guard: crate::mutation::GitIndexLock,
}
impl IndexEdit {
    fn new(index: &Path) -> Result<Self> {
        let guard = crate::mutation::GitIndexLock::acquire(index)?;
        let (scratch, original) = guard.copy_index()?;
        Ok(Self {
            original,
            scratch,
            _guard: guard,
        })
    }
    fn publish(&self) -> Result<()> {
        let stage = tempfile::NamedTempFile::new_in(
            self.original.parent().context("index has no parent")?,
        )?;
        fs::copy(self.scratch.path(), stage.path())?;
        stage.persist(&self.original)?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum OutputMode {
    Normal,
    BaseAuto { quiet: bool },
}

impl OutputMode {
    fn is_base_auto(self) -> bool {
        matches!(self, Self::BaseAuto { .. })
    }

    fn emit_stderr(self) -> bool {
        match self {
            Self::Normal => true,
            Self::BaseAuto { quiet } => !quiet,
        }
    }
}

pub fn run(repo: &Repo, only: &[String], style: &str, dry_run: bool, force: bool) -> Result<i32> {
    run_with_mode(repo, only, style, dry_run, force, OutputMode::Normal)
}

pub fn run_auto(repo: &Repo, quiet: bool) -> Result<i32> {
    run_with_mode(
        repo,
        &[],
        "merge",
        false,
        false,
        OutputMode::BaseAuto { quiet },
    )
}

fn run_with_mode(
    repo: &Repo,
    only: &[String],
    style: &str,
    dry_run: bool,
    force: bool,
    mode: OutputMode,
) -> Result<i32> {
    repo.assert_no_pull()?;
    if dry_run && let Some(state) = read_state(repo)? {
        return preview_pending(&state, only);
    }
    repo.assert_no_sync()?;
    if dry_run {
        return execute(repo, only, style, None, force, mode);
    }
    let index = repo.index_path(true)?;
    let edit = match IndexEdit::new(&index) {
        Ok(edit) => edit,
        Err(error) if index.with_file_name("index.lock").exists() => {
            let mut state = original_state(repo, WorkingFiles::new())?;
            state.unapplied = true;
            save_state(repo, &state)?;
            return Err(error.context(
                "sync could not acquire the overlay index; run overgit sync --abort and retry",
            ));
        }
        Err(error) => return Err(error),
    };
    let refs = repo.hold_overlay_head()?;
    let result = execute(
        &repo.with_overlay_index(edit.scratch.path()),
        only,
        style,
        Some(&edit),
        force,
        mode,
    );
    drop(refs);
    drop(edit);
    match result {
        Err(error) if repo.local("sync.json").exists() => match abort_inner(repo, false) {
            Ok(_) => Err(error.context("sync failed and was rolled back")),
            Err(rollback) => Err(error.context(format!(
                "sync failed and rollback was incomplete ({rollback:#}); run overgit sync --abort after removing the obstruction"
            ))),
        },
        other => other,
    }
}

fn execute(
    repo: &Repo,
    only: &[String],
    style: &str,
    index: Option<&IndexEdit>,
    force: bool,
    mode: OutputMode,
) -> Result<i32> {
    let dry_run = index.is_none();
    let plans = plans(repo, only, style)?;
    let mut changed = false;
    let mut missing = false;
    for (path, action) in &plans.actions {
        let label = match action {
            Action::None => continue,
            Action::Missing => {
                missing = true;
                if !dry_run && mode.emit_stderr() {
                    crate::format::eprintln_labeled(
                        "",
                        "warning:",
                        crate::format::Style::Warning,
                        &format!("missing {path:?}; run overgit attach before syncing it"),
                    );
                }
                "missing"
            }
            _ => {
                changed = true;
                "sync"
            }
        };
        if dry_run {
            crate::say!("{label}\t{path:?}");
        }
    }
    let Some(index) = index else {
        return Ok(if changed || missing { 4 } else { 0 });
    };
    if !changed {
        if missing {
            return Ok(4);
        }
        if !mode.is_base_auto() {
            crate::say!("already up to date");
        }
        return Ok(0);
    }
    let code = apply_plans(repo, plans, index, force, mode)?;
    Ok(if code == 0 && missing { 4 } else { code })
}

fn preview_pending(state: &State, only: &[String]) -> Result<i32> {
    let manifest: Manifest = serde_json::from_slice(&state.manifest.data)?;
    for path in only {
        ensure!(
            state.work.contains_key(path)
                || (manifest.opaque.contains(path)
                    && state
                        .work
                        .keys()
                        .any(|p| manifest.opaque_directory(p) == Some(path.as_str()))),
            "path {path:?} is outside the pending sync"
        );
    }
    if !state.completed {
        crate::say!("sync was interrupted; run overgit sync --abort before retrying");
        return Ok(4);
    }
    let mut pending = false;
    for path in state
        .pending
        .keys()
        .filter(|path| selected(&manifest, only, path))
    {
        crate::say!(
            "pending\t{path:?}; run overgit sync --inspect {path:?}, then overgit resolve or overgit sync --abort"
        );
        pending = true;
    }
    Ok(if pending { 4 } else { 0 })
}

pub(crate) fn is_interrupted(repo: &Repo) -> bool {
    crate::repo::read_json::<serde_json::Value>(&repo.local("sync.json"))
        .ok()
        .is_some_and(|state| state["completed"] == false)
}

fn apply_plans(
    repo: &Repo,
    plan: Plan,
    index: &IndexEdit,
    force: bool,
    mode: OutputMode,
) -> Result<i32> {
    let manifest = repo.manifest()?;
    let repo = &repo.with_layout(plan.work.keys().chain(manifest.entries.keys()));
    // Check dirty uncommitted content before writing sync state or touching disk.
    for (path, action) in &plan.actions {
        let before = plan.work.get(path).and_then(Option::as_ref);
        let check_unmerged_delete = matches!(
            action,
            Action::Hide | Action::Drop | Action::Update(_, None)
        );
        if check_unmerged_delete
            && let Some(current) = before
            && !force
        {
            let base = repo.indexed(path, false)?;
            ensure!(
                repo.is_clean_work(path, current, base.as_ref(), false)?,
                "uncommitted changes at {path:?}; commit them or use --force to overwrite"
            );
        }
    }
    let mut state = original_state(repo, plan.work)?;
    for (path, action) in &plan.actions {
        if let Action::Pending(pending, _) = action {
            state.pending.insert(path.clone(), pending.clone());
        }
    }
    save_state(repo, &state)?;
    apply_plans_inner(repo, plan.actions, &mut state, index, force, mode)
}

fn pending_hint(path: &str, situation: &Situation) -> String {
    match situation {
        Situation::Conflict => format!(
            "edit markers, then run overgit resolve {path:?}, or run overgit resolve --keep {path:?}, overgit resolve --replace {path:?}, or overgit resolve --take-upstream {path:?}"
        ),
        Situation::Binary => format!(
            "run overgit resolve --keep {path:?} or overgit resolve --take-upstream {path:?} (or --replace to ignore future upstream changes)"
        ),
        Situation::Deleted => format!(
            "run overgit resolve --keep {path:?} or overgit resolve --take-upstream {path:?}"
        ),
        Situation::Collision => format!(
            "run overgit resolve --adopt {path:?} or overgit resolve --take-upstream {path:?} (or --replace to ignore future upstream changes)"
        ),
        Situation::Whiteout => format!(
            "run overgit resolve --keep {path:?}, or inspect with overgit sync --inspect {path:?}"
        ),
    }
}

fn apply_plans_inner(
    repo: &Repo,
    actions: Vec<(String, Action)>,
    state: &mut State,
    index: &IndexEdit,
    force: bool,
    mode: OutputMode,
) -> Result<i32> {
    let mut manifest = repo.manifest()?;
    let update_manifest = actions.iter().any(|(_, action)| {
        matches!(
            action,
            Action::Drop | Action::Update(..) | Action::Pending(..)
        )
    });
    repo.skip_many(
        actions
            .iter()
            .filter_map(|(path, action)| matches!(action, Action::Hide).then_some(path.as_str())),
        true,
    )?;
    let mut synced_explicit = 0usize;
    for (path, action) in actions {
        let before = &state.work[&path];
        match action {
            Action::None | Action::Missing => {}
            Action::Hide => {
                if before.is_some() {
                    let base = repo.indexed(&path, false)?;
                    repo.replace_managed(&manifest, &path, None, base.as_ref(), force)?;
                }
                if !mode.is_base_auto() {
                    crate::say!("hid {path:?}");
                }
            }
            Action::Drop => {
                manifest.entries.remove(&path);
                repo.unstage_path(&path)?;
                repo.skip(&path, false)?;
                repo.replace(&path, None, None, force)?;
                synced_explicit += 1;
            }
            Action::Update(entry, value) => {
                repo.skip(&path, true)?;
                if let Some(value) = &value {
                    repo.stage(&path, value)?;
                    repo.replace(&path, Some(value), before.as_ref(), force)?;
                } else {
                    repo.unstage_path(&path)?;
                    repo.replace(&path, None, None, force)?;
                }
                manifest.entries.insert(path.clone(), entry);
                synced_explicit += 1;
                if !mode.is_base_auto() {
                    crate::say!("synced {path:?}");
                }
            }
            Action::Pending(pending, markers) => {
                repo.skip(&path, true)?;
                if let Some(markers) = markers {
                    repo.replace(&path, Some(&markers), before.as_ref(), force)?;
                }
                if mode.emit_stderr() {
                    let action_hint = pending_hint(&path, &pending.situation);
                    crate::format::eprintln_labeled(
                        "",
                        "warning:",
                        crate::format::Style::Warning,
                        &format!("decision pending {path:?}  {action_hint}"),
                    );
                }
            }
        }
    }
    if update_manifest {
        repo.save_manifest(&manifest)?;
        index.publish()?;
    }
    if state.pending.is_empty() {
        finish(repo)?;
        if mode.is_base_auto() && mode.emit_stderr() && synced_explicit > 0 {
            let noun = if synced_explicit == 1 {
                "path"
            } else {
                "paths"
            };
            crate::format::eprintln_labeled(
                "",
                "overgit:",
                crate::format::Style::Info,
                &format!("synced {synced_explicit} owned {noun}."),
            );
        }
        Ok(0)
    } else {
        crate::ops::excludes(repo)?;
        state.completed = true;
        save_state(repo, state)?;
        Ok(3)
    }
}

pub fn abort(repo: &Repo) -> Result<i32> {
    abort_inner(repo, true)
}

fn abort_inner(repo: &Repo, announce: bool) -> Result<i32> {
    repo.assert_no_pull()?;
    let state = read_state(repo)?.context("no sync is in progress")?;
    if state.unapplied {
        fs::remove_file(repo.local("sync.json"))?;
        return Ok(0);
    }
    let manifest: Manifest = serde_json::from_slice(&state.manifest.data)?;
    let repo = &repo.with_layout(state.work.keys().chain(manifest.entries.keys()));
    let index = repo.index_path(true)?;
    let _index_guard = crate::mutation::GitIndexLock::acquire(&index)?;
    let _refs = repo.hold_overlay_head()?;
    state.check_checkout(repo)?;
    let base_guard = crate::mutation::GitIndexLock::acquire(&repo.index_path(false)?)?;
    for path in base_flags(repo, &state.work)?.keys() {
        ensure!(
            state.base_flags.contains_key(path),
            "base started tracking {path:?} while sync was pending; resolve it before aborting"
        );
    }
    restore_shared_index(repo, state.shared_index.as_ref())?;
    for entry in repo.overlay_snapshots(true)? {
        entry?;
    }
    repo.restore_objects(&state.indexed)?;
    crate::mutation::restore_checkout(
        repo,
        &index,
        &state.manifest,
        &state.index.data,
        &state.work,
        &state.directories,
    )?;
    repo.set_base_flags(
        state
            .base_flags
            .iter()
            .map(|(path, flags)| (path.as_str(), *flags)),
        Some(&base_guard),
    )?;
    finish(repo)?;
    if announce {
        crate::say!("sync aborted");
    }
    Ok(0)
}

fn markers_remain(data: &[u8]) -> bool {
    data.split(|byte| *byte == b'\n').any(|line| {
        [b"<<<<<<<", b"=======", b">>>>>>>"].iter().any(|marker| {
            line.starts_with(*marker)
                && (line.len() == 7 || line.get(7).is_some_and(u8::is_ascii_whitespace))
        })
    })
}

fn valid_decision(pending: &Pending, decision: Option<&str>) -> bool {
    match decision {
        None => matches!(pending.situation, Situation::Conflict),
        Some("adopt") => matches!(pending.situation, Situation::Collision),
        Some("keep") => !matches!(pending.situation, Situation::Collision),
        Some("replace" | "take-upstream" | "drop") => {
            !matches!(pending.situation, Situation::Whiteout)
        }
        _ => false,
    }
}

fn resolved(
    repo: &Repo,
    path: &str,
    pending: &Pending,
    decision: Option<&str>,
    force: bool,
) -> Result<(Option<Snapshot>, Option<Situation>)> {
    match decision {
        None => {
            let work = repo.work(path)?.context("resolved file is missing")?;
            ensure!(
                force || !markers_remain(&work.data),
                "conflict markers remain at {path:?}; edit them or use --force"
            );
            Ok((Some(work), None))
        }
        Some("keep") if matches!(pending.situation, Situation::Whiteout) => Ok((None, None)),
        Some("keep" | "replace") => Ok((Some(pending.ours.clone()), None)),
        Some("take-upstream" | "drop") => Ok((pending.upstream.clone(), None)),
        Some("adopt") => match merge(
            repo,
            &Snapshot {
                mode: pending.ours.mode.clone(),
                data: Vec::new(),
            },
            &pending.ours,
            pending
                .upstream
                .as_ref()
                .context("collision has no upstream snapshot")?,
            "merge",
        )? {
            Merge::Clean(value) => Ok((Some(value), None)),
            Merge::Conflict(value) => Ok((Some(value), Some(Situation::Conflict))),
            Merge::Binary => Ok((Some(pending.ours.clone()), Some(Situation::Binary))),
        },
        Some(_) => bail!("invalid resolve decision"),
    }
}

fn resolution_state(repo: &Repo, paths: &[String], decision: Option<&str>) -> Result<State> {
    let existing = read_state(repo)?;
    let state = if let Some(state) = existing {
        state.check_checkout(repo)?;
        state
    } else {
        ensure!(decision.is_some(), "no sync is in progress");
        let plans = plans(repo, paths, "merge")?;
        let mut state = original_state(repo, plans.work)?;
        for (path, action) in plans.actions {
            let pending = match action {
                Action::Pending(pending, _) => pending,
                Action::Update(entry, None)
                    if entry.kind == Kind::Delete && decision == Some("keep") =>
                {
                    Pending {
                        situation: Situation::Whiteout,
                        ours: entry
                            .base
                            .clone()
                            .context("whiteout has no base snapshot")?,
                        upstream: entry.base,
                    }
                }
                _ => bail!("path {path:?} does not need a decision"),
            };
            state.pending.insert(path, pending);
        }
        state
    };
    ensure!(
        state.completed || !repo.local("sync.json").exists(),
        "sync was interrupted before applying every path; run overgit sync --abort and retry"
    );
    Ok(state)
}

fn report_still_pending(path: &str, situation: &Situation) {
    let shown = crate::format::display_path(path);
    match situation {
        Situation::Conflict => {
            crate::say!(
                "conflict in {shown}: edit conflict markers, then run overgit resolve {shown}"
            );
        }
        Situation::Binary => {
            crate::say!(
                "binary conflict in {shown}: run overgit resolve --keep {shown} or overgit resolve --take-upstream {shown}"
            );
        }
        _ => {
            crate::say!("still pending {shown}");
        }
    }
}

fn format_path_list(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| crate::format::display_path(p).into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

fn resolved_entry(decision: Option<&str>, pending: &Pending) -> Entry {
    if decision == Some("replace") {
        if pending.upstream.is_some() {
            Entry::replace()
        } else {
            Entry::owned(None)
        }
    } else {
        let mut entry = Entry::owned(pending.upstream.clone());
        if matches!(pending.situation, Situation::Whiteout) {
            entry.kind = Kind::Delete;
        }
        entry
    }
}

pub fn resolve(repo: &Repo, paths: &[String], decision: Option<&str>, force: bool) -> Result<i32> {
    repo.assert_no_pull()?;
    ensure!(!paths.is_empty(), "resolve needs at least one path");
    let index = IndexEdit::new(&repo.index_path(true)?)?;
    let repo = &repo.with_overlay_index(index.scratch.path());
    let _refs = repo.hold_overlay_head()?;
    let mut state = resolution_state(repo, paths, decision)?;
    state.completed = true;
    let mut values = BTreeMap::new();
    for path in paths {
        let pending = state
            .pending
            .get(path)
            .with_context(|| format!("path {path:?} is not waiting for resolution"))?;
        ensure!(
            valid_decision(pending, decision),
            "invalid decision for {path:?}; use the choices reported by sync"
        );
        ensure!(
            repo.tree_snapshot(path, false)? == pending.upstream,
            "base HEAD changed at {path:?} since sync; abort and retry the sync"
        );
        repo.assert_base_unstaged(path)?;
        if !matches!(decision, Some("drop" | "take-upstream")) && pending.upstream.is_none() {
            ensure!(
                !path.contains('\n') && !path.ends_with('\r'),
                "added path cannot be represented in Git exclude at {path:?}"
            );
        }
        values.insert(
            path.clone(),
            resolved(repo, path, pending, decision, force)?,
        );
    }
    save_state(repo, &state)?;
    let mut manifest = repo.manifest()?;
    let mut resolved_clean = Vec::new();
    for (path, (mut value, remaining)) in values {
        let mut pending = state
            .pending
            .remove(&path)
            .context("resolution disappeared")?;
        let drop = matches!(decision, Some("drop" | "take-upstream"));
        let hidden = drop && manifest.is_masked(&path);
        if hidden {
            value = None;
        }
        if drop {
            manifest.entries.remove(&path);
            repo.unstage_path(&path)?;
            repo.skip(&path, hidden)?;
        } else {
            manifest
                .entries
                .insert(path.clone(), resolved_entry(decision, &pending));
            if let Some(value) = &value {
                repo.stage(&path, value)?;
            }
            repo.skip(&path, true)?;
        }
        repo.replace(&path, value.as_ref(), None, true)?;
        if hidden {
            repo.prune_masked(&manifest, &path)?;
        }
        if let Some(situation) = remaining {
            report_still_pending(&path, &situation);
            pending.situation = situation;
            state.pending.insert(path, pending);
        } else {
            resolved_clean.push(path);
        }
        repo.save_manifest(&manifest)?;
        index.publish()?;
        save_state(repo, &state)?;
    }
    crate::ops::excludes(repo)?;
    if state.pending.is_empty() {
        finish(repo)?;
        crate::say!(
            "resolved {}; sync complete",
            format_path_list(&resolved_clean)
        );
        Ok(0)
    } else {
        if !resolved_clean.is_empty() {
            let remaining = state.pending.len();
            let noun = if remaining == 1 {
                "pending path"
            } else {
                "pending paths"
            };
            crate::say!(
                "resolved {} ({remaining} {noun} remaining)",
                format_path_list(&resolved_clean)
            );
        }
        Ok(3)
    }
}

pub(crate) fn pending_paths(repo: &Repo) -> Result<Vec<String>> {
    Ok(read_state(repo)?.map_or_else(Vec::new, |state| state.pending.into_keys().collect()))
}

pub fn inspect(repo: &Repo, path: &str) -> Result<i32> {
    repo.assert_no_pull()?;
    let state = read_state(repo)?.context("no sync is in progress")?;
    let pending = state
        .pending
        .get(path)
        .with_context(|| format!("path {path:?} is not pending"))?;
    let report = serde_json::json!({
        "path": path,
        "situation": pending.situation,
        "ours": pending.ours,
        "upstream": pending.upstream,
        "worktree": repo.work(path)?,
        "saved_overlay": repo.indexed(path, true)?,
    });
    crate::print_json(&report)?;
    Ok(0)
}
