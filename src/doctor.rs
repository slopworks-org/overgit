use crate::{
    git,
    model::{Entry, Kind, MANIFEST, Manifest, Snapshot},
    mutation, ops,
    repo::Repo,
};
use anyhow::{Context as _, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write as _},
    path::PathBuf,
};

mod findings;
pub use findings::{Problem, Severity};

pub fn run(repo: &Repo, fix: bool, rebuild: bool, porcelain: bool) -> Result<i32> {
    if fix && repo.require_overlay().is_ok() && repo.assert_idle().is_ok() {
        if mutation::pending(repo) {
            mutation::recover(repo).context("cannot recover interrupted local mutation; original snapshots remain in mutation.json")?;
        }
        if !repo.local("sync.json").exists() && crate::pull::state_summary(repo)?.is_none() {
            let mut paths: BTreeSet<_> = repo
                .index(true)?
                .keys()
                .filter(|path| path.as_str() != MANIFEST)
                .cloned()
                .collect();
            if let Some(manifest) = load_manifest(repo, rebuild, &mut Vec::new())? {
                paths.extend(repo.managed_files(&manifest)?.into_keys());
            }
            let repo = &repo.with_layout(&paths);
            let paths: Vec<_> = paths
                .into_iter()
                .filter(|path| crate::model::validate_path(path).is_ok() && repo.work(path).is_ok())
                .collect();
            mutation::run(repo, &paths, || examine(repo, true, rebuild))?;
        }
    }
    let problems = diagnose(repo)?;
    if porcelain {
        crate::print_json(&problems)?;
    } else {
        let mut out = io::stdout().lock();
        if problems.is_empty() {
            writeln!(out, "healthy")?;
        }
        for finding in &problems {
            writeln!(
                out,
                "{}{}  {}",
                finding.code,
                finding.location(),
                finding.message
            )?;
            writeln!(out, "  {}", finding.hint)?;
        }
    }
    let warnings = problems.iter().any(|p| p.severity == Severity::Warning);
    Ok(if warnings { 4 } else { 0 })
}
pub fn diagnose(repo: &Repo) -> Result<Vec<Problem>> {
    examine(&repo.for_inspection(), false, false)
}
fn examine(repo: &Repo, fix: bool, rebuild: bool) -> Result<Vec<Problem>> {
    let mut audit = Audit {
        repo,
        fix,
        problems: Vec::new(),
    };
    audit.context()?;
    if let Err(error) = repo.require_overlay() {
        audit.report(
            findings::OVERLAY_UNAVAILABLE
                .because(format!("overlay storage is absent or damaged ({error:#})")),
        );
        if repo.root.join(".overgit").exists() {
            audit.report(findings::CLEAN_UNPROTECTED);
        }
        return Ok(audit.problems);
    }
    let index = match repo.index(true) {
        Ok(index) => index,
        Err(error) => {
            audit.report(findings::OVERLAY_INDEX_INVALID.because(error.to_string()));
            return Ok(audit.problems);
        }
    };
    let Some(mut manifest) = load_manifest(repo, rebuild, &mut audit.problems)? else {
        return Ok(audit.problems);
    };
    if !index.contains_key(MANIFEST) {
        audit.report(findings::MANIFEST_UNTRACKED.at(MANIFEST));
    }
    let orphans: Vec<_> = index
        .keys()
        .filter(|path| path.as_str() != MANIFEST && !manifest.entries.contains_key(*path))
        .cloned()
        .collect();
    for path in &orphans {
        audit.report(findings::ORPHAN_OVERLAY_FILE.at(path));
        if fix && rebuild {
            manifest
                .entries
                .insert(path.clone(), inferred_entry(repo, path)?);
        }
    }
    manifest.validate()?;
    if fix {
        protect_and_save_manifest(repo, &manifest, rebuild && !orphans.is_empty())?;
    }
    let files = repo.managed_files(&manifest)?;
    let repo = &repo.with_layout(files.keys());
    let mut audit = Audit { repo, ..audit };
    audit.base_context(&manifest)?;
    audit.detach_context(&manifest, &files)?;
    audit.check_config()?;
    let staged = audit.opaque_context(&manifest)?;
    audit.check_flags(&files, &staged)?;
    let mut paths: Vec<_> = files.keys().collect();
    paths.sort_by_key(|path| manifest.entries.contains_key(*path));
    for path in paths {
        let result = if let Some(entry) = manifest.entries.get(path) {
            audit.check_file(path, entry)
        } else if !repo.detached() && !index.contains_key(path) && !staged.contains(path) {
            audit.check_opaque_file(&manifest, path)
        } else {
            Ok(())
        };
        if let Err(error) = result {
            audit.report(
                findings::PATH_UNAVAILABLE
                    .at(path)
                    .because(error.to_string()),
            );
        }
    }
    audit.check_excludes(&manifest)?;
    Ok(audit.problems)
}

struct Audit<'a> {
    repo: &'a Repo,
    fix: bool,
    problems: Vec<Problem>,
}

impl Audit<'_> {
    fn report(&mut self, finding: Problem) {
        self.problems.push(finding);
    }

    fn opaque_context(&mut self, manifest: &Manifest) -> Result<BTreeSet<String>> {
        let staged = self.repo.staged_masked_files(manifest)?;
        for path in &staged {
            let message = if manifest.opaque_directory(path).is_some() {
                "base has staged changes inside an opaque directory"
            } else {
                "base has staged changes matching a delete pattern"
            };
            self.report(findings::STAGED_MASKED_FILE.at(path).because(message));
        }
        for dir in &manifest.opaque {
            self.report(findings::OPAQUE_DIRECTORY.at(dir));
        }
        for pattern in &manifest.patterns {
            self.report(findings::DELETE_PATTERN.at(pattern));
        }
        Ok(staged)
    }

    fn check_excludes(&mut self, manifest: &Manifest) -> Result<()> {
        match ops::exclude_bytes(self.repo, Some(manifest), !self.repo.detached()) {
            Ok(wanted) => {
                if !self.repo.excludes_match(&wanted) {
                    self.report(findings::BASE_EXCLUDE_DRIFT);
                    if self.fix {
                        self.repo.protect(&wanted)?;
                    }
                }
            }
            Err(error) => {
                self.report(findings::BASE_EXCLUDE_UNAVAILABLE.because(error.to_string()));
            }
        }
        Ok(())
    }

    fn context(&mut self) -> Result<()> {
        self.recovery_context();
        if let Err(error) = self.repo.assert_idle() {
            let message = error.to_string();
            let code = if message.contains("sparse") {
                findings::BASE_SPARSE_CHECKOUT
            } else {
                findings::BASE_OPERATION_IN_PROGRESS
            };
            self.report(code.because(message));
        }
        if mutation::pending(self.repo) {
            self.report(findings::MUTATION_INTERRUPTED);
        }
        self.sync_context();
        match crate::pull::state_summary(self.repo) {
            Ok(Some(state)) => self.report(findings::PULL_IN_PROGRESS.because(state.to_string())),
            Err(error) => self.report(findings::PULL_STATE_INVALID.because(error.to_string())),
            _ => {}
        }
        if self.repo.detached() {
            match crate::repo::read_json::<serde_json::Value>(&self.repo.local("detached.json"))
                .ok()
            {
                Some(marker) if marker["complete"] == false => {
                    self.report(findings::DETACH_INTERRUPTED);
                }
                None => self.report(findings::DETACH_MARKER_INVALID),
                _ => {}
            }
        }
        let ignore = self.repo.root.join(".gitignore");
        if self.repo.index_file(".gitignore", false)?.is_some()
            && let Ok(bytes) = fs::read(ignore)
            && bytes.split(|byte| *byte == b'\n').any(|line| {
                matches!(
                    line.strip_suffix(b"\r").unwrap_or(line),
                    b"# overgit begin" | b"# overgit end"
                )
            })
        {
            self.report(findings::TRACKED_IGNORE_OVERGIT.at(".gitignore"));
        }
        Ok(())
    }

    fn sync_context(&mut self) {
        let interrupted = crate::sync::is_interrupted(self.repo);
        match crate::sync::pending_paths(self.repo) {
            Ok(paths) if self.repo.local("sync.json").exists() && !interrupted => {
                self.report(
                    findings::SYNC_IN_PROGRESS
                        .because(format!("sync has {} pending paths", paths.len())),
                );
            }
            Err(error) => self.report(findings::SYNC_STATE_INVALID.because(error.to_string())),
            _ => {}
        }
        if interrupted {
            self.report(findings::SYNC_INTERRUPTED);
        }
    }

    fn recovery_context(&mut self) {
        const LOCATION: &str = ".overgit/local/backups";
        match recovery_entries(self.repo) {
            Ok((0, _)) => {}
            Ok((count, unsafe_entries)) => {
                self.report(findings::RECOVERY_ENTRIES.at(LOCATION).because(format!(
                    "{count} local recovery entries; contents and recoverability have not been validated"
                )));
                if unsafe_entries != 0 {
                    self.report(findings::RECOVERY_STORAGE_UNSAFE.at(LOCATION).because(format!(
                        "{unsafe_entries} symlink or special entries were not followed or opened"
                    )));
                }
            }
            Err(error) => self.report(findings::RECOVERY_STORAGE_UNAVAILABLE.at(LOCATION).because(
                format!("cannot safely inventory local recovery storage ({error:#})"),
            )),
        }
    }

    fn config_drift(&mut self, problem: Problem) -> Result<()> {
        self.report(problem);
        if self.fix {
            crate::bootstrap::configure(self.repo)?;
        }
        Ok(())
    }

    fn check_config(&mut self) -> Result<()> {
        let config = |key| self.repo.probe(true, &["config", "--get", key]);
        let configured = config("core.worktree")
            .context("cannot read overlay core.worktree")?
            .unwrap_or_default();
        let actual_git = PathBuf::from(git::text(
            self.repo.overlay(["rev-parse", "--absolute-git-dir"])?,
        )?);
        if actual_git.join(configured).canonicalize().ok().as_ref() != Some(&self.repo.root) {
            self.config_drift(findings::OVERLAY_WORKTREE_INVALID)?;
        }
        for (key, expected) in [("core.bare", "false"), ("status.showUntrackedFiles", "no")] {
            if config(key)
                .context("cannot read overlay config")?
                .as_deref()
                != Some(expected)
            {
                self.config_drift(
                    findings::OVERLAY_CONFIG_DRIFT.because(format!("{key} should be {expected}")),
                )?;
            }
        }
        if crate::bootstrap::overlay_excludes(self.repo)?.is_some() {
            self.config_drift(findings::OVERLAY_EXCLUDE_DRIFT)?;
        }
        if self
            .repo
            .head_bytes(true, "cannot read overlay HEAD")?
            .is_none()
        {
            self.report(findings::OVERLAY_UNBORN);
        }
        Ok(())
    }

    fn check_flags(
        &mut self,
        files: &BTreeMap<String, Kind>,
        staged: &BTreeSet<String>,
    ) -> Result<()> {
        let flags = self.repo.flag_bytes(None)?;
        let mut need_skip = Vec::new();
        for (path, tag) in git::flag_records(&flags) {
            let flags = git::IndexFlags::from(tag);
            let owned = files.contains_key(path);
            if flags.assume {
                self.report(findings::ASSUME_UNCHANGED.at(path).fixable(owned));
                if self.fix && owned && !staged.contains(path) && self.repo.work(path).is_ok() {
                    self.repo
                        .base(["update-index", "--no-assume-unchanged", "--", path])?;
                }
            }
            if flags.skip {
                if !owned {
                    self.report(findings::UNOWNED_SKIP.at(path));
                }
            } else if owned && !self.repo.detached() && !staged.contains(path) {
                self.report(findings::OWNED_SKIP_MISSING.at(path));
                if self.fix && self.repo.work(path).is_ok() {
                    need_skip.push(path);
                }
            }
        }
        self.repo.skip_many(need_skip, true)?;
        Ok(())
    }

    fn check_opaque_file(&mut self, manifest: &Manifest, path: &str) -> Result<()> {
        if self.case_mismatch(path)? {
            return Ok(());
        }
        if self.repo.work(path)?.is_some() {
            let issue = if manifest.opaque_directory(path).is_some() {
                findings::OPAQUE_FILE_VISIBLE
            } else {
                findings::PATTERN_FILE_VISIBLE
            };
            self.report(issue.at(path));
            if self.fix {
                let base = self.repo.indexed(path, false)?;
                self.repo
                    .replace_managed(manifest, path, None, base.as_ref(), false)?;
            }
        }
        Ok(())
    }

    fn check_file(&mut self, path: &str, entry: &Entry) -> Result<()> {
        self.repo.validate_leaf(path)?;
        let base = self.repo.indexed(path, false)?;
        let upstream = self.repo.tree_snapshot(path, false)?;
        if base != upstream {
            self.report(findings::BASE_INDEX_DIVERGENCE.at(path));
        }
        let transition = match entry.kind {
            Kind::Add if base.is_some() => Some(findings::ADD_COLLISION),
            Kind::Override | Kind::Delete if upstream.is_none() => Some(findings::UPSTREAM_DELETED),
            _ => None,
        };
        if let Some(issue) = transition {
            self.report(issue.at(path));
        }
        if self.case_mismatch(path)? || self.repo.detached() {
            return Ok(());
        }
        self.check_content(path, entry.kind, base.as_ref())
    }

    fn check_content(&mut self, path: &str, kind: Kind, base: Option<&Snapshot>) -> Result<()> {
        let mut indexed = self.repo.indexed(path, true)?;
        if kind != Kind::Delete && indexed.is_none() {
            self.report(findings::OVERLAY_CONTENT_MISSING.at(path));
            if self.fix {
                indexed = self
                    .repo
                    .tree_snapshot(path, true)?
                    .or(self.repo.work(path)?);
                if let Some(value) = &indexed {
                    self.repo.stage(path, value)?;
                }
            }
            if indexed.is_none() {
                return Ok(());
            }
        }
        let mut rescued_whiteout = None;
        if kind == Kind::Delete
            && let Some(saved) = indexed.take()
        {
            self.report(findings::WHITEOUT_TRACKED.at(path));
            if self.fix {
                if !self.repo.is_committed(path, &saved)? {
                    self.repo.rescue(path, &saved)?;
                    rescued_whiteout = Some(saved);
                }
                self.repo.unstage_path(path)?;
            }
        }
        let work = self.repo.work(path)?;
        let drift = if kind == Kind::Delete {
            work.is_some()
        } else {
            work.is_none()
                || (work.as_ref() == base && work != indexed)
                || work
                    .as_ref()
                    .zip(indexed.as_ref())
                    .is_some_and(|(work, saved)| work.data == saved.data && work.mode != saved.mode)
        };
        if drift {
            self.report(findings::WORKTREE_DRIFT.at(path));
            if self.fix {
                let saved = if work.is_some() && work == rescued_whiteout {
                    rescued_whiteout.as_ref()
                } else {
                    base
                };
                self.repo.replace(path, indexed.as_ref(), saved, false)?;
            }
        }
        Ok(())
    }

    fn case_mismatch(&mut self, path: &str) -> Result<bool> {
        if !self.repo.masked_leaf(path)?
            && let Some(actual) = different_case(self.repo, path)?
        {
            self.report(
                findings::PATH_CASE_MISMATCH
                    .at(path)
                    .because(format!("disk path is spelled {actual:?}")),
            );
            return Ok(true);
        }
        Ok(false)
    }

    fn base_context(&mut self, manifest: &Manifest) -> Result<()> {
        let Some(branch) = self.repo.branch(false, false)? else {
            self.report(findings::BASE_DETACHED);
            return Ok(());
        };
        let upstream =
            git::text(
                self.repo
                    .base(["for-each-ref", "--format=%(upstream)", &branch])?,
            )?;
        if upstream.is_empty()
            || self
                .repo
                .probe(false, &["rev-parse", "--verify", "--quiet", "HEAD"])?
                .is_none()
            || self
                .repo
                .probe(false, &["rev-parse", "--verify", "--quiet", &upstream])?
                .is_none()
        {
            return Ok(());
        }
        for path in self.repo.upstream_changes(manifest, &upstream)? {
            self.report(findings::BASE_PULL_OWNED.at(&path));
        }
        Ok(())
    }

    fn detach_context(
        &mut self,
        manifest: &Manifest,
        files: &BTreeMap<String, Kind>,
    ) -> Result<()> {
        if !self.repo.detached() || files.is_empty() {
            return Ok(());
        }
        for (path, kind) in files {
            let expected = self.repo.mounted_file(path, *kind)?;
            if self.repo.work(path)? != expected {
                return Ok(());
            }
            let flags = self.repo.base(["ls-files", "-v", "-z", "--", path])?;
            if !flags.is_empty() && !matches!(flags.first(), Some(b'S' | b's')) {
                return Ok(());
            }
        }
        let wanted = ops::exclude_bytes(self.repo, Some(manifest), true)?;
        if self.repo.excludes_match(&wanted) {
            self.report(findings::DETACH_MARKER_STALE);
        }
        Ok(())
    }
}

fn recovery_entries(repo: &Repo) -> Result<(usize, usize)> {
    let path = repo.local("backups");
    crate::repo::ensure_not_symlink(&path)?;
    let entries = crate::repo::optional(fs::read_dir(path))?
        .into_iter()
        .flatten();
    let mut count = 0;
    let mut unsafe_entries = 0;
    for entry in entries {
        // Inspect entry types only. Recovery payloads and archive trees can be
        // arbitrarily large or incomplete, and must never be traversed here.
        let kind = entry?.file_type()?;
        count += 1;
        if !kind.is_dir() && !kind.is_file() {
            unsafe_entries += 1;
        }
    }
    Ok((count, unsafe_entries))
}

fn manifest_candidates(repo: &Repo) -> Result<impl Iterator<Item = Snapshot>> {
    Ok([
        repo.indexed(MANIFEST, true)?,
        repo.tree_snapshot(MANIFEST, true)?,
    ]
    .into_iter()
    .flatten())
}
fn load_manifest(
    repo: &Repo,
    rebuild: bool,
    problems: &mut Vec<Problem>,
) -> Result<Option<Manifest>> {
    if let Ok(manifest) = repo.manifest() {
        return Ok(Some(manifest));
    }
    problems.push(findings::MANIFEST_INVALID.at(MANIFEST));
    if let Some(manifest) =
        manifest_candidates(repo)?.find_map(|value| value.manifest("manifest").ok())
    {
        return Ok(Some(manifest));
    }
    if !rebuild {
        return Ok(None);
    }
    let mut manifest = Manifest::default();
    for path in repo
        .index(true)?
        .keys()
        .filter(|path| path.as_str() != MANIFEST)
    {
        manifest
            .entries
            .insert(path.clone(), inferred_entry(repo, path)?);
    }
    manifest.validate()?;
    Ok(Some(manifest))
}
fn inferred_entry(repo: &Repo, path: &str) -> Result<Entry> {
    repo.safe_path(path)?;
    Ok(Entry::owned(repo.indexed(path, false)?))
}

fn different_case(repo: &Repo, path: &str) -> Result<Option<String>> {
    let mut directory = repo.root.clone();
    let mut spelling = Vec::new();
    for component in path.split('/') {
        let mut found = None;
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str()
                && name.eq_ignore_ascii_case(component)
            {
                found = Some(name.to_owned());
                if name == component {
                    break;
                }
            }
        }
        let Some(found) = found else {
            return Ok(None);
        };
        directory.push(&found);
        spelling.push(found);
        if directory.is_symlink() || !directory.is_dir() {
            break;
        }
    }
    let actual = spelling.join("/");
    Ok((actual != path).then_some(actual))
}

fn protect_and_save_manifest(repo: &Repo, manifest: &Manifest, reconstructed: bool) -> Result<()> {
    // Establish the complete shared exclusion union before accepting reconstructed
    // ownership or writing any private bytes into the shared working tree.
    let protection = ops::exclude_bytes(repo, Some(manifest), !repo.detached())?;
    repo.protect(&protection)?;
    let indexed = repo.indexed(MANIFEST, true)?;
    let invalid_index = indexed
        .as_ref()
        .filter(|value| value.manifest("manifest").is_err());
    if repo.manifest().is_err() || indexed.is_none() || invalid_index.is_some() || reconstructed {
        if let Ok(data) = fs::read(repo.root.join(MANIFEST)) {
            repo.rescue(MANIFEST, &Snapshot::regular(data))?;
        }
        if let Some(value) = invalid_index {
            repo.rescue("invalid indexed manifest", value)?;
        }
        repo.save_manifest(manifest)?;
    }
    Ok(())
}
