use crate::{
    format::{RenderConfig, Style, write_labeled, write_path_list},
    git,
    model::{Entry, Kind, MANIFEST, Manifest, Snapshot},
    mutation, ops,
    repo::{
        LEGACY_OVERLAY_GIT_DIR, OVERLAY_GIT_DIR, Repo, atomic_write, ensure_not_symlink, optional,
        read_admin_gitdir, read_gitfile_target, same_existing_path,
    },
    worktree::{
        OverlayWorktreeStatus, StaleWorktree, inspect_overlay_worktrees, prune_stale_unlocked,
    },
};
use anyhow::{Context as _, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::ffi::OsStrExt as _,
    path::PathBuf,
};

mod findings;
pub use findings::{Problem, Severity};

#[derive(Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "mirrors the independent CLI flags for overgit doctor"
)]
pub struct Options {
    pub fix: bool,
    pub rebuild: bool,
    pub porcelain: bool,
    pub verbose: bool,
}

pub fn run(repo: &Repo, options: Options) -> Result<i32> {
    let (problems, fix_report) = if options.fix {
        let (problems, report) = run_fix(repo, options.rebuild)?;
        (problems, Some(report))
    } else {
        (diagnose(repo)?, None)
    };
    if options.porcelain {
        crate::print_json(&problems)?;
    } else if !crate::QUIET.load(std::sync::atomic::Ordering::Relaxed) {
        let mut out = io::stdout().lock();
        render_human(&mut out, &problems, fix_report.as_ref(), options.verbose)?;
    }
    let warnings = problems.iter().any(|p| p.severity == Severity::Warning);
    Ok(if warnings { 4 } else { 0 })
}

fn run_fix(repo: &Repo, rebuild: bool) -> Result<(Vec<Problem>, FixReport)> {
    let mut actions = FixActions::default();
    let can_recover = !repo.is_broken_external_worktree()?
        && repo.require_overlay().is_ok()
        && repo.assert_idle().is_ok();
    if can_recover && mutation::pending(repo) {
        mutation::recover(repo).context(
            "cannot recover interrupted local mutation; original snapshots remain in mutation.json",
        )?;
        actions.recovered_mutation = true;
    }
    let initial = diagnose(repo)?;
    let can_mutate = can_recover
        && !repo.local("sync.json").exists()
        && crate::pull::state_summary(repo).is_ok_and(|state| state.is_none());
    let mut mutation_ran = false;
    let mut has_valid_manifest_candidate = false;
    let mut indexed_manifest_repair = None;
    if can_mutate {
        actions.migrated_legacy = initial
            .iter()
            .any(|p| p.code == "legacy-overlay-gitdir" && p.fixable);
        actions.refreshed_hooks = initial
            .iter()
            .any(|p| p.code == "stale-managed-hooks" && p.fixable);
        has_valid_manifest_candidate = !rebuild
            && initial.iter().any(|p| p.code == "manifest-invalid")
            && manifest_candidates(repo)?.any(|v| v.manifest("manifest").is_ok());
        let invalid_indexed_manifest = !initial.iter().any(|p| {
            matches!(
                p.code,
                "manifest-invalid" | "manifest-untracked" | "overlay-index-invalid"
            )
        }) && repo
            .indexed(MANIFEST, true)?
            .is_some_and(|v| v.manifest("manifest").is_err());
        mutation_ran = invalid_indexed_manifest
            || initial
                .iter()
                .any(|p| is_actionable_in_mutation(p, rebuild, has_valid_manifest_candidate));
        if actions.migrated_legacy {
            actions.pruned_worktrees = migrate_legacy_overlay(repo)?;
        }
        if actions.refreshed_hooks {
            crate::bootstrap::refresh_managed_hooks(repo)?;
        }
        if mutation_ran {
            run_mutation_repair(repo, rebuild)?;
            if invalid_indexed_manifest {
                indexed_manifest_repair = Some(
                    repo.indexed(MANIFEST, true)?
                        .is_some_and(|v| v.manifest("manifest").is_ok()),
                );
            }
        }
    }
    let mutation_outcome = if mutation_ran {
        MutationOutcome::Ran {
            has_valid_manifest_candidate,
            indexed_manifest_repair,
        }
    } else {
        MutationOutcome::Skipped {
            can_mutate,
            has_valid_manifest_candidate,
        }
    };
    let did_run_fix = actions.migrated_legacy || actions.refreshed_hooks || mutation_ran;
    if did_run_fix {
        let problems = diagnose(repo)?;
        let report = build_fix_report(&initial, &problems, &actions, mutation_outcome, rebuild);
        Ok((problems, report))
    } else {
        let report = build_fix_report(&initial, &initial, &actions, mutation_outcome, rebuild);
        Ok((initial, report))
    }
}

fn run_mutation_repair(repo: &Repo, rebuild: bool) -> Result<()> {
    let paths = {
        let inspect = repo.for_inspection();
        let mut paths: BTreeSet<_> = inspect
            .index(true)?
            .keys()
            .filter(|path| path.as_str() != MANIFEST)
            .cloned()
            .collect();
        if let Some(manifest) = load_manifest(&inspect, rebuild, &mut Vec::new())? {
            paths.extend(inspect.managed_files(&manifest)?.into_keys());
        }
        paths
    };
    let repo = &repo.with_layout(&paths);
    let paths: Vec<_> = paths
        .into_iter()
        .filter(|path| crate::model::validate_path(path).is_ok() && repo.work(path).is_ok())
        .collect();
    mutation::run(repo, &paths, || {
        examine(&repo.for_inspection(), true, rebuild)
    })?;
    Ok(())
}

#[derive(Default)]
struct FixActions {
    recovered_mutation: bool,
    migrated_legacy: bool,
    pruned_worktrees: Vec<OsString>,
    refreshed_hooks: bool,
}

#[derive(Clone, Copy)]
enum MutationOutcome {
    Ran {
        has_valid_manifest_candidate: bool,
        indexed_manifest_repair: Option<bool>,
    },
    Skipped {
        can_mutate: bool,
        has_valid_manifest_candidate: bool,
    },
}

#[derive(Default)]
struct FixReport {
    fixed: Vec<String>,
    skipped: Vec<String>,
}

fn is_actionable_in_mutation(
    finding: &Problem,
    rebuild: bool,
    has_valid_manifest_candidate: bool,
) -> bool {
    match finding.code {
        "manifest-invalid" => rebuild || has_valid_manifest_candidate,
        "orphan-overlay-file" => rebuild,
        "manifest-untracked"
        | "overlay-worktree-invalid"
        | "overlay-config-drift"
        | "overlay-exclude-drift"
        | "overlay-content-missing"
        | "base-exclude-drift" => true,
        "opaque-file-visible"
        | "pattern-file-visible"
        | "whiteout-tracked"
        | "worktree-drift"
        | "assume-unchanged"
        | "owned-skip-missing" => finding.fixable,
        _ => false,
    }
}

fn build_fix_report(
    initial: &[Problem],
    final_problems: &[Problem],
    actions: &FixActions,
    mutation: MutationOutcome,
    rebuild: bool,
) -> FixReport {
    let mut report = FixReport::default();
    if actions.recovered_mutation {
        report
            .fixed
            .push("recovered interrupted local mutation".to_owned());
    }
    if actions.migrated_legacy
        && !final_problems
            .iter()
            .any(|p| p.code == "legacy-overlay-gitdir")
    {
        if actions.pruned_worktrees.len() == 1 {
            report.fixed.push(format!(
                "pruned 1 stale overlay worktree ({:?})",
                actions.pruned_worktrees[0].to_string_lossy()
            ));
        } else if actions.pruned_worktrees.len() > 1 {
            let ids = actions
                .pruned_worktrees
                .iter()
                .map(|id| format!("{:?}", id.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(", ");
            report.fixed.push(format!(
                "pruned {} stale overlay worktrees ({ids})",
                actions.pruned_worktrees.len()
            ));
        }
        report
            .fixed
            .push("migrated .overgit/.git to .overgit/gitdir".to_owned());
    }
    if actions.refreshed_hooks
        && !final_problems
            .iter()
            .any(|p| p.code == "stale-managed-hooks")
    {
        report.fixed.push("refreshed managed base hooks".to_owned());
    }
    let (can_mutate, has_valid_manifest_candidate) = match mutation {
        MutationOutcome::Ran {
            has_valid_manifest_candidate,
            indexed_manifest_repair,
        } => {
            match indexed_manifest_repair {
                Some(true) => report
                    .fixed
                    .push(format!("repaired invalid indexed manifest {MANIFEST:?}")),
                Some(false) => report.skipped.push(format!(
                    "invalid indexed manifest {MANIFEST:?}: remained unresolved after repair"
                )),
                None => {}
            }
            record_mutation_outcomes(
                &mut report,
                initial,
                final_problems,
                rebuild,
                has_valid_manifest_candidate,
            );
            (true, has_valid_manifest_candidate)
        }
        MutationOutcome::Skipped {
            can_mutate,
            has_valid_manifest_candidate,
        } => (can_mutate, has_valid_manifest_candidate),
    };
    record_skipped_blockers(
        &mut report,
        final_problems,
        can_mutate,
        rebuild,
        has_valid_manifest_candidate,
    );
    report
}

fn record_mutation_outcomes(
    report: &mut FixReport,
    initial: &[Problem],
    final_problems: &[Problem],
    rebuild: bool,
    has_valid_manifest_candidate: bool,
) {
    let mut remaining_counts: BTreeMap<(&str, Option<&str>), usize> = BTreeMap::new();
    for problem in final_problems {
        *remaining_counts
            .entry((problem.code, problem.path.as_deref()))
            .or_default() += 1;
    }
    let mut resolved_groups: Vec<(&'static str, usize, Option<&str>, bool)> = Vec::new();
    let mut resolved_index: BTreeMap<&'static str, usize> = BTreeMap::new();
    for finding in initial {
        if !is_actionable_in_mutation(finding, rebuild, has_valid_manifest_candidate) {
            continue;
        }
        let key = (finding.code, finding.path.as_deref());
        if let Some(count) = remaining_counts.get_mut(&key)
            && *count > 0
        {
            *count -= 1;
            report.skipped.push(format!(
                "{}{}: remained unresolved after repair",
                finding.code,
                finding.location()
            ));
            continue;
        }
        if let Some(&idx) = resolved_index.get(finding.code) {
            resolved_groups[idx].1 += 1;
            resolved_groups[idx].3 &= finding.path.is_some();
        } else {
            let idx = resolved_groups.len();
            resolved_index.insert(finding.code, idx);
            resolved_groups.push((
                finding.code,
                1,
                finding.path.as_deref(),
                finding.path.is_some(),
            ));
        }
    }
    for (code, count, first_path, all_have_paths) in resolved_groups {
        if count == 1 {
            let location = first_path.map_or_else(String::new, |p| format!(" {p:?}"));
            report.fixed.push(format!("repaired {code}{location}"));
        } else if all_have_paths {
            report
                .fixed
                .push(format!("repaired {code} ({count} paths)"));
        } else {
            report.fixed.push(format!("repaired {code} ({count})"));
        }
    }
}

fn record_skipped_blockers(
    report: &mut FixReport,
    final_problems: &[Problem],
    can_mutate: bool,
    rebuild: bool,
    has_valid_manifest_candidate: bool,
) {
    let mut orphan_count = 0usize;
    let mut orphan_first_location: Option<String> = None;
    let mut orphan_all_have_paths = true;
    for problem in final_problems {
        match problem.code {
            "legacy-overlay-gitdir" if !problem.fixable => {
                report.skipped.push(format!(
                    "{}{}: blocked; see warning below",
                    problem.code,
                    problem.location()
                ));
            }
            "orphan-overlay-file" if can_mutate && !rebuild => {
                orphan_count += 1;
                orphan_all_have_paths &= problem.path.is_some();
                if orphan_first_location.is_none() {
                    orphan_first_location = Some(problem.location());
                }
            }
            "manifest-invalid" if can_mutate && !rebuild && !has_valid_manifest_candidate => {
                report.skipped.push(format!(
                    "{}{}: no valid index or HEAD copy survives; requires --rebuild",
                    problem.code,
                    problem.location()
                ));
            }
            _ => {}
        }
    }
    if orphan_count == 1 {
        let location = orphan_first_location.unwrap_or_default();
        report
            .skipped
            .push(format!("orphan-overlay-file{location}: requires --rebuild"));
    } else if orphan_count > 1 {
        let label = if orphan_all_have_paths {
            format!("orphan-overlay-file ({orphan_count} paths)")
        } else {
            format!("orphan-overlay-file ({orphan_count})")
        };
        report.skipped.push(format!("{label}: requires --rebuild"));
    }
    if !can_mutate && final_problems.iter().any(|p| p.fixable) {
        const BLOCKERS: &[&str] = &[
            "external-overlay-worktree",
            "overlay-unavailable",
            "base-operation-in-progress",
            "base-sparse-checkout",
            "sync-in-progress",
            "sync-interrupted",
            "sync-state-invalid",
            "pull-in-progress",
            "pull-state-invalid",
        ];
        let active: Vec<_> = BLOCKERS
            .iter()
            .copied()
            .filter(|code| final_problems.iter().any(|p| p.code == *code))
            .collect();
        if active.is_empty() {
            report.skipped.push(
                "automatic repairs: blocked by active repository state or operation".to_owned(),
            );
        } else {
            report.skipped.push(format!(
                "automatic repairs: blocked by {}",
                active.join(", ")
            ));
        }
    }
}

fn render_human(
    out: &mut impl io::Write,
    problems: &[Problem],
    fix_report: Option<&FixReport>,
    verbose: bool,
) -> io::Result<()> {
    render_human_with(out, problems, fix_report, verbose, RenderConfig::stdout())
}

fn render_human_with(
    out: &mut impl io::Write,
    problems: &[Problem],
    fix_report: Option<&FixReport>,
    verbose: bool,
    cfg: RenderConfig,
) -> io::Result<()> {
    let mut warnings = Vec::new();
    let mut other_infos = Vec::new();
    let mut opaque_count = 0usize;
    let mut pattern_count = 0usize;
    for finding in problems {
        match finding.severity {
            Severity::Warning => warnings.push(finding),
            Severity::Info => {
                if !verbose && finding.code == "opaque-directory" {
                    opaque_count += 1;
                } else if !verbose && finding.code == "delete-pattern" {
                    pattern_count += 1;
                } else {
                    other_infos.push(finding);
                }
            }
        }
    }
    if let Some(report) = fix_report {
        render_fix_summary(out, report, !warnings.is_empty(), cfg)?;
    }
    if warnings.is_empty() {
        write_labeled(out, cfg, "", "healthy", Style::Success, "")?;
    } else {
        render_warnings(out, &warnings, verbose, cfg)?;
    }
    let has_info = !other_infos.is_empty() || opaque_count > 0 || pattern_count > 0;
    if !warnings.is_empty() && has_info {
        writeln!(out)?;
    }
    render_infos(out, &other_infos, opaque_count, pattern_count, cfg)
}

fn render_fix_summary(
    out: &mut impl io::Write,
    report: &FixReport,
    has_warnings: bool,
    cfg: RenderConfig,
) -> io::Result<()> {
    for item in &report.fixed {
        write_labeled(out, cfg, "", "fixed:", Style::Success, item)?;
    }
    if report.fixed.is_empty() {
        let message = if has_warnings {
            "nothing to fix automatically"
        } else {
            "nothing to fix"
        };
        write_labeled(out, cfg, "", "fix:", Style::Info, message)?;
    }
    for item in &report.skipped {
        write_labeled(out, cfg, "", "skipped:", Style::Warning, item)?;
    }
    if has_warnings {
        writeln!(out)?;
    }
    Ok(())
}

fn render_warnings(
    out: &mut impl io::Write,
    warnings: &[&Problem],
    verbose: bool,
    cfg: RenderConfig,
) -> io::Result<()> {
    let mut groups: Vec<(&Problem, Vec<&Problem>)> = Vec::new();
    let mut group_index: BTreeMap<(&str, &str, &str, bool), usize> = BTreeMap::new();
    for &finding in warnings {
        let key = (
            finding.code,
            finding.message.as_ref(),
            finding.hint,
            finding.fixable,
        );
        if let Some(&idx) = group_index.get(&key) {
            groups[idx].1.push(finding);
        } else {
            let idx = groups.len();
            group_index.insert(key, idx);
            groups.push((finding, vec![finding]));
        }
    }
    for (idx, (first, items)) in groups.into_iter().enumerate() {
        if idx > 0 {
            writeln!(out)?;
        }
        if items.len() == 1 {
            let body = format!("{}{}  {}", first.code, first.location(), first.message);
            write_labeled(out, cfg, "", "warning:", Style::Warning, &body)?;
            write_labeled(out, cfg, "  ", "hint:", Style::Hint, first.hint)?;
            continue;
        }
        let paths: Vec<_> = items.iter().filter_map(|p| p.path.as_deref()).collect();
        let count = items.len();
        let body = if paths.len() == count {
            format!("{} ({count} paths)  {}", first.code, first.message)
        } else {
            format!("{} ({count})  {}", first.code, first.message)
        };
        write_labeled(out, cfg, "", "warning:", Style::Warning, &body)?;
        if !paths.is_empty() {
            let (shown, remaining) = if verbose || paths.len() <= 5 {
                (&paths[..], 0)
            } else {
                (&paths[..5], paths.len() - 5)
            };
            write_path_list(out, cfg, "  ", "paths:", shown, remaining)?;
        }
        write_labeled(out, cfg, "  ", "hint:", Style::Hint, first.hint)?;
    }
    Ok(())
}

fn render_infos(
    out: &mut impl io::Write,
    other_infos: &[&Problem],
    opaque_count: usize,
    pattern_count: usize,
    cfg: RenderConfig,
) -> io::Result<()> {
    for (idx, finding) in other_infos.iter().enumerate() {
        if idx > 0 {
            writeln!(out)?;
        }
        let body = format!(
            "{}{}  {}",
            finding.code,
            finding.location(),
            finding.message
        );
        write_labeled(out, cfg, "", "info:", Style::Info, &body)?;
        write_labeled(out, cfg, "  ", "hint:", Style::Hint, finding.hint)?;
    }
    let mut routine = Vec::new();
    if opaque_count > 0 {
        let noun = if opaque_count == 1 {
            "opaque directory"
        } else {
            "opaque directories"
        };
        routine.push(format!("{opaque_count} {noun}"));
    }
    if pattern_count > 0 {
        let noun = if pattern_count == 1 {
            "delete pattern"
        } else {
            "delete patterns"
        };
        routine.push(format!("{pattern_count} {noun}"));
    }
    if !routine.is_empty() {
        if !other_infos.is_empty() {
            writeln!(out)?;
        }
        let body = format!(
            "{} active; run overgit list or overgit doctor --verbose to view",
            routine.join(", ")
        );
        write_labeled(out, cfg, "", "info:", Style::Info, &body)?;
    }
    Ok(())
}
pub fn diagnose(repo: &Repo) -> Result<Vec<Problem>> {
    examine(&repo.for_inspection(), false, false)
}
fn examine(repo: &Repo, fix: bool, rebuild: bool) -> Result<Vec<Problem>> {
    let mut audit = Audit {
        repo,
        fix,
        problems: Vec::new(),
        to_stage: Vec::new(),
        to_unstage: Vec::new(),
    };
    audit.context()?;
    if repo.has_conflicting_overlay_dirs() {
        audit.report(findings::OVERLAY_GITDIR_CONFLICT.at(".overgit"));
    }
    if repo.is_broken_external_worktree()? {
        audit.report(findings::EXTERNAL_OVERLAY_WORKTREE.at(".overgit"));
        return Ok(audit.problems);
    }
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
    if repo.uses_legacy_overlay_dir() {
        report_legacy_overlay_gitdir(&mut audit, repo);
    }
    if crate::bootstrap::has_stale_managed_hooks(repo)? {
        audit.report(findings::STALE_MANAGED_HOOKS);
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
    if audit.fix {
        audit.repo.stage_many(
            audit
                .to_stage
                .iter()
                .map(|(path, value)| (path.as_str(), value)),
        )?;
        audit
            .repo
            .unstage_many(audit.to_unstage.iter().map(String::as_str))?;
    }
    audit.check_excludes(&manifest)?;
    Ok(audit.problems)
}

fn report_legacy_overlay_gitdir(audit: &mut Audit<'_>, repo: &Repo) {
    match legacy_migration_plan(repo) {
        Ok(MigrationPlan::Main { stale_unlocked, .. }) if !stale_unlocked.is_empty() => {
            let message = if stale_unlocked.len() == 1 {
                format!(
                    "overlay uses legacy .overgit/.git layout with 1 stale unlocked worktree ({:?})",
                    stale_unlocked[0].id.to_string_lossy()
                )
            } else {
                format!(
                    "overlay uses legacy .overgit/.git layout with {} stale unlocked worktrees",
                    stale_unlocked.len()
                )
            };
            audit.report(
                findings::LEGACY_OVERLAY_GITDIR
                    .at(LEGACY_OVERLAY_GIT_DIR)
                    .fixable(true)
                    .with_hint(
                        "run overgit doctor --fix to prune stale unlocked worktrees and migrate, or run overgit worktree prune first",
                    )
                    .because(message),
            );
        }
        Ok(_) => audit.report(findings::LEGACY_OVERLAY_GITDIR.at(LEGACY_OVERLAY_GIT_DIR)),
        Err(LegacyBlocker::LockedWorktree { id }) => audit.report(
            findings::LEGACY_OVERLAY_GITDIR
                .at(LEGACY_OVERLAY_GIT_DIR)
                .fixable(false)
                .with_hint(
                    "unlock the worktree with overgit git worktree unlock <path> or remove its lock file, run overgit worktree prune, then retry overgit doctor --fix",
                )
                .because(format!(
                    "legacy .overgit/.git migration blocked: linked worktree {} is locked and unreachable",
                    id.display()
                )),
        ),
        Err(LegacyBlocker::BrokenExternal { id, overgit_dir }) => audit.report(
            findings::LEGACY_OVERLAY_GITDIR
                .at(LEGACY_OVERLAY_GIT_DIR)
                .fixable(false)
                .with_hint(
                    "remove the broken checkout, run overgit worktree prune, then retry overgit doctor --fix",
                )
                .because(format!(
                    "legacy .overgit/.git migration blocked: linked worktree {} is a broken external checkout at {}",
                    id.display(),
                    overgit_dir.display()
                )),
        ),
        Err(LegacyBlocker::Other(reason)) => audit.report(
            findings::LEGACY_OVERLAY_GITDIR
                .at(LEGACY_OVERLAY_GIT_DIR)
                .fixable(false)
                .with_hint(
                    "repair the worktree or run overgit worktree prune, then retry overgit doctor --fix",
                )
                .because(format!(
                    "legacy .overgit/.git migration blocked: {reason}"
                )),
        ),
    }
}

struct Audit<'a> {
    repo: &'a Repo,
    fix: bool,
    problems: Vec<Problem>,
    to_stage: Vec<(String, Snapshot)>,
    to_unstage: Vec<String>,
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
            Ok(Some(state)) => {
                let message = if state["install_interrupted"] == true {
                    "pull installation was interrupted".to_owned()
                } else {
                    let count = state["conflicted"].as_array().map_or(0, Vec::len);
                    if count == 1 {
                        "pull has 1 conflicted path".to_owned()
                    } else {
                        format!("pull has {count} conflicted paths")
                    }
                };
                self.report(findings::PULL_IN_PROGRESS.because(message));
            }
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
                let count = paths.len();
                let noun = if count == 1 { "path" } else { "paths" };
                self.report(
                    findings::SYNC_IN_PROGRESS.because(format!("sync has {count} pending {noun}")),
                );
            }
            Err(error) => self.report(findings::SYNC_STATE_INVALID.because(error.to_string())),
            _ => {}
        }
        if interrupted {
            self.report(findings::SYNC_INTERRUPTED);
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
        let config = |key| self.repo.config_get(true, key);
        let configured = config("core.worktree")
            .context("cannot read overlay core.worktree")?
            .unwrap_or_default();
        let actual_git = self.repo.overlay_git_dir()?;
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
        let mut flag_updates: BTreeMap<&str, git::IndexFlags> = BTreeMap::new();
        for (path, tag) in git::flag_records(&flags) {
            let current = git::IndexFlags::from(tag);
            let mut desired = current;
            let owned = files.contains_key(path);
            if current.assume {
                let can_fix = owned && !staged.contains(path) && self.repo.work(path).is_ok();
                let hint = if can_fix {
                    "run overgit doctor --fix to clear this flag"
                } else if owned {
                    "fix the staged change or path error first"
                } else {
                    "left under your control; clear it with git update-index --no-assume-unchanged <path> if unwanted"
                };
                self.report(
                    findings::ASSUME_UNCHANGED
                        .at(path)
                        .fixable(can_fix)
                        .with_hint(hint),
                );
                if self.fix && can_fix {
                    desired.assume = false;
                }
            }
            if current.skip {
                if !owned {
                    self.report(findings::UNOWNED_SKIP.at(path));
                }
            } else if owned && !self.repo.detached() && !staged.contains(path) {
                let can_fix = self.repo.work(path).is_ok();
                let mut finding = findings::OWNED_SKIP_MISSING.at(path);
                if !can_fix {
                    finding = finding
                        .fixable(false)
                        .with_hint("fix the path error above before hiding it from the base");
                }
                self.report(finding);
                if self.fix && can_fix {
                    desired.skip = true;
                }
            }
            if desired.assume != current.assume || desired.skip != current.skip {
                flag_updates.insert(path, desired);
            }
        }
        self.repo.set_base_flags(flag_updates, None)?;
        Ok(())
    }

    fn check_opaque_file(&mut self, manifest: &Manifest, path: &str) -> Result<()> {
        if self.case_mismatch(path)? {
            return Ok(());
        }
        if let Some(current) = self.repo.work(path)? {
            let issue = if manifest.opaque_directory(path).is_some() {
                findings::OPAQUE_FILE_VISIBLE
            } else {
                findings::PATTERN_FILE_VISIBLE
            };
            let base = self.repo.indexed(path, false)?;
            let clean = self
                .repo
                .is_clean_work(path, &current, base.as_ref(), false)?;
            let mut finding = issue.at(path);
            if !clean {
                finding = finding
                    .fixable(false)
                    .because("visible masked base file has uncommitted local edits")
                    .with_hint(
                        "commit or discard local edits, or run overgit sync --force to hide it",
                    );
            }
            self.report(finding);
            if self.fix && clean {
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
                    value.validate()?;
                    self.to_stage.push((path.to_owned(), value.clone()));
                }
            }
            if indexed.is_none() {
                return Ok(());
            }
        }
        if kind == Kind::Delete
            && let Some(saved) = indexed.take()
        {
            let clean_staged = self.repo.is_committed(path, &saved)? || base == Some(&saved);
            let mut finding = findings::WHITEOUT_TRACKED.at(path);
            if !clean_staged {
                finding = finding
                    .fixable(false)
                    .because("whiteout has uncommitted staged content in the overlay index")
                    .with_hint(
                        "inspect with overgit git show :<path>, then remove it from the overlay index manually",
                    );
            }
            self.report(finding);
            if self.fix && clean_staged {
                self.to_unstage.push(path.to_owned());
            }
        }
        let work = self.repo.work(path)?;
        let mode_only = kind != Kind::Delete
            && work
                .as_ref()
                .zip(indexed.as_ref())
                .is_some_and(|(work, saved)| work.data == saved.data && work.mode != saved.mode);
        let drift = if kind == Kind::Delete {
            work.is_some()
        } else {
            work.is_none() || (work.as_ref() == base && work != indexed) || mode_only
        };
        if drift {
            let clean_work = match &work {
                None => true,
                Some(_) if mode_only => true,
                Some(current) => {
                    self.repo
                        .is_clean_work(path, current, base, kind != Kind::Delete)?
                }
            };
            let mut finding = findings::WORKTREE_DRIFT.at(path);
            if !clean_work {
                finding = finding
                    .fixable(false)
                    .because("worktree has uncommitted local edits at a drifted path")
                    .with_hint(
                        "commit or discard local edits, or run overgit attach --force to overwrite",
                    );
            }
            self.report(finding);
            if self.fix && clean_work {
                self.repo.replace(path, indexed.as_ref(), base, mode_only)?;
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
        if let Some(short) = branch.strip_prefix("refs/heads/")
            && matches!(
                self.repo
                    .config_entry(false, &format!("branch.{short}.remote")),
                Ok(crate::repo::ConfigEntry::Missing)
            )
        {
            return Ok(());
        }
        let upstream =
            git::text(
                self.repo
                    .base(["for-each-ref", "--format=%(upstream)", &branch])?,
            )?;
        if upstream.is_empty()
            || !self.repo.head_exists(false)?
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
        let mut flags_map: Option<BTreeMap<String, u8>> = None;
        for (path, kind) in files {
            let expected = self.repo.mounted_file(path, *kind)?;
            if self.repo.work(path)? != expected {
                return Ok(());
            }
            let map = if let Some(map) = &flags_map {
                map
            } else {
                let bytes = self.repo.flag_bytes(None)?;
                let mut map = BTreeMap::new();
                for (name, tag) in git::flag_records(&bytes) {
                    map.entry(name.to_owned()).or_insert(tag);
                }
                flags_map.insert(map)
            };
            if let Some(&tag) = map.get(path.as_str())
                && !git::IndexFlags::from(tag).skip
            {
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
    if let Ok(Some(manifest)) = crate::pull::pending_before_manifest(repo) {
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
        repo.save_manifest(manifest)?;
    }
    Ok(())
}

enum LegacyBlocker {
    LockedWorktree { id: OsString },
    BrokenExternal { id: OsString, overgit_dir: PathBuf },
    Other(String),
}

impl From<anyhow::Error> for LegacyBlocker {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(format!("{error:#}"))
    }
}

enum MigrationPlan {
    Linked {
        legacy_gitfile: PathBuf,
        preferred_gitfile: PathBuf,
        worktree_git_dir: PathBuf,
    },
    Main {
        legacy_dir: PathBuf,
        preferred_dir: PathBuf,
        worktrees: Vec<LinkedWorktreeMigration>,
        stale_unlocked: Vec<StaleWorktree>,
    },
}

struct LinkedWorktreeMigration {
    id: OsString,
    linked_gitfile: PathBuf,
    sibling_gitdir: Option<PathBuf>,
}

fn legacy_migration_plan(repo: &Repo) -> std::result::Result<MigrationPlan, LegacyBlocker> {
    let legacy = repo.root.join(LEGACY_OVERLAY_GIT_DIR);
    let preferred = repo.root.join(OVERLAY_GIT_DIR);
    ensure_not_symlink(&legacy)?;
    ensure_not_symlink(&preferred)?;
    if preferred.try_exists().map_err(anyhow::Error::from)? {
        return Err(LegacyBlocker::Other(format!(
            "conflicting {} already exists",
            preferred.display()
        )));
    }
    let meta = optional(fs::symlink_metadata(&legacy))?
        .with_context(|| format!("missing legacy overlay at {}", legacy.display()))?;
    if meta.is_file() {
        return plan_linked_legacy_migration(legacy, preferred).map_err(LegacyBlocker::from);
    }
    if meta.is_dir() {
        return plan_main_legacy_migration(legacy, preferred);
    }
    Err(LegacyBlocker::Other(format!(
        "unsupported overlay metadata type at {}",
        legacy.display()
    )))
}

fn plan_linked_legacy_migration(legacy: PathBuf, preferred: PathBuf) -> Result<MigrationPlan> {
    let worktree_git_dir = read_gitfile_target(&legacy)?;
    let dir_meta = optional(fs::symlink_metadata(&worktree_git_dir))?.with_context(|| {
        format!(
            "worktree admin directory {} is missing",
            worktree_git_dir.display()
        )
    })?;
    ensure!(
        !dir_meta.file_type().is_symlink() && dir_meta.is_dir(),
        "invalid worktree admin directory {}",
        worktree_git_dir.display()
    );
    let worktree_git_dir = worktree_git_dir.canonicalize()?;
    let back_target = read_admin_gitdir(&worktree_git_dir.join("gitdir"))?;
    ensure!(
        same_existing_path(&back_target, &legacy)?,
        "worktree admin gitdir does not point back to {}",
        legacy.display()
    );
    Ok(MigrationPlan::Linked {
        legacy_gitfile: legacy,
        preferred_gitfile: preferred,
        worktree_git_dir,
    })
}

fn plan_main_legacy_migration(
    legacy: PathBuf,
    preferred: PathBuf,
) -> std::result::Result<MigrationPlan, LegacyBlocker> {
    let mut worktrees = Vec::new();
    let mut stale_unlocked = Vec::new();
    for status in inspect_overlay_worktrees(&legacy)? {
        match status {
            OverlayWorktreeStatus::ReachableValid { id, gitfile } => {
                let sibling_gitdir = plan_sibling_gitdir(&gitfile)?;
                worktrees.push(LinkedWorktreeMigration {
                    id,
                    linked_gitfile: gitfile,
                    sibling_gitdir,
                });
            }
            OverlayWorktreeStatus::UnreachableUnlocked {
                id,
                admin_dir,
                target,
            } => {
                stale_unlocked.push(StaleWorktree {
                    id,
                    admin_dir,
                    target,
                });
            }
            OverlayWorktreeStatus::UnreachableLocked { id, .. } => {
                return Err(LegacyBlocker::LockedWorktree { id });
            }
            OverlayWorktreeStatus::ReachableBrokenExternal { id, overgit_dir } => {
                return Err(LegacyBlocker::BrokenExternal { id, overgit_dir });
            }
            OverlayWorktreeStatus::ReachableInvalid { id, reason } => {
                return Err(LegacyBlocker::Other(format!(
                    "linked worktree {} is invalid: {reason}",
                    id.display()
                )));
            }
            OverlayWorktreeStatus::InvalidAdminEntry { id, reason } => {
                return Err(LegacyBlocker::Other(format!(
                    "worktree admin entry {} is invalid: {reason}",
                    id.display()
                )));
            }
        }
    }
    Ok(MigrationPlan::Main {
        legacy_dir: legacy,
        preferred_dir: preferred,
        worktrees,
        stale_unlocked,
    })
}

fn plan_sibling_gitdir(linked_gitfile: &std::path::Path) -> Result<Option<PathBuf>> {
    let overgit_dir = linked_gitfile
        .parent()
        .filter(|parent| parent.file_name() == Some(OsStr::new(".overgit")));
    if linked_gitfile.file_name() == Some(OsStr::new(".git"))
        && let Some(parent) = overgit_dir
    {
        let candidate = parent.join("gitdir");
        ensure_not_symlink(&candidate)?;
        ensure!(
            !candidate.try_exists()?,
            "linked worktree already has {}",
            candidate.display()
        );
        return Ok(Some(candidate));
    }
    Ok(None)
}

fn migrate_legacy_overlay(repo: &Repo) -> Result<Vec<OsString>> {
    if !repo.uses_legacy_overlay_dir()
        || repo.has_conflicting_overlay_dirs()
        || repo.is_broken_external_worktree()?
    {
        return Ok(Vec::new());
    }
    let Ok(plan) = legacy_migration_plan(repo) else {
        return Ok(Vec::new());
    };
    match plan {
        MigrationPlan::Linked {
            legacy_gitfile,
            preferred_gitfile,
            worktree_git_dir,
        } => {
            fs::rename(&legacy_gitfile, &preferred_gitfile)?;
            let mut admin_bytes = preferred_gitfile.as_os_str().as_bytes().to_vec();
            admin_bytes.push(b'\n');
            atomic_write(&worktree_git_dir.join("gitdir"), &admin_bytes)?;
            repo.invalidate_overlay();
            Ok(Vec::new())
        }
        MigrationPlan::Main {
            legacy_dir,
            preferred_dir,
            worktrees,
            stale_unlocked,
        } => {
            let pruned = prune_stale_unlocked(&legacy_dir, &stale_unlocked)?;
            fs::rename(&legacy_dir, &preferred_dir)?;
            for worktree in worktrees {
                let new_id_dir = preferred_dir.join("worktrees").join(&worktree.id);
                let mut gitfile_bytes = b"gitdir: ".to_vec();
                gitfile_bytes.extend_from_slice(new_id_dir.as_os_str().as_bytes());
                gitfile_bytes.push(b'\n');
                atomic_write(&worktree.linked_gitfile, &gitfile_bytes)?;
                if let Some(sibling_gitdir) = worktree.sibling_gitdir {
                    fs::rename(&worktree.linked_gitfile, &sibling_gitdir)?;
                    let mut admin_bytes = sibling_gitdir.as_os_str().as_bytes().to_vec();
                    admin_bytes.push(b'\n');
                    atomic_write(&new_id_dir.join("gitdir"), &admin_bytes)?;
                }
            }
            repo.invalidate_overlay();
            Ok(pruned)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    fn sample_problem(
        severity: Severity,
        code: &'static str,
        path: Option<&str>,
        message: &'static str,
        hint: &'static str,
    ) -> Problem {
        Problem {
            severity,
            code,
            path: path.map(str::to_owned),
            fixable: false,
            message: Cow::Borrowed(message),
            hint,
        }
    }

    #[test]
    fn render_human_separates_warning_blocks_and_expands_in_verbose_mode() {
        let mut problems = vec![
            sample_problem(
                Severity::Warning,
                "legacy-overlay-gitdir",
                Some(".overgit/.git"),
                "legacy .overgit/.git migration blocked: linked worktree old is locked and unreachable",
                "unlock the worktree with overgit git worktree unlock <path> or remove its lock file, run overgit worktree prune, then retry overgit doctor --fix",
            ),
            sample_problem(
                Severity::Warning,
                "unowned-skip",
                Some("file.txt"),
                "base has an unowned skip-worktree flag",
                "clear it explicitly if unwanted; doctor does not adopt it",
            ),
        ];
        for i in 1..=6 {
            problems.push(sample_problem(
                Severity::Warning,
                "base-pull-owned",
                Some(&format!("f{i}")),
                "fetched upstream changes an owned path",
                "run overgit base pull",
            ));
        }
        problems.push(sample_problem(
            Severity::Info,
            "opaque-directory",
            Some("dir_a"),
            "base files in this directory are hidden while attached",
            "use overgit untrack <dir> to expose its base files",
        ));
        problems.push(sample_problem(
            Severity::Info,
            "delete-pattern",
            Some("*.bak"),
            "base files matching this pattern are hidden while attached",
            "use overgit untrack --pattern <pattern> to expose matching base files",
        ));

        let cfg = RenderConfig {
            width: 72,
            color: false,
        };
        let mut compact_out = Vec::new();
        render_human_with(&mut compact_out, &problems, None, false, cfg).unwrap();
        let compact = String::from_utf8(compact_out).unwrap();
        let compact_flat = compact.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(compact.contains("\n\nwarning: unowned-skip"), "{compact}");
        assert!(compact.contains("(+1 more)"), "{compact}");
        assert!(
            compact_flat.contains(
                "info: 1 opaque directory, 1 delete pattern active; run overgit list or overgit doctor --verbose to view"
            ),
            "{compact}"
        );
        for line in compact.lines() {
            if !line.is_empty()
                && !line.starts_with("warning:")
                && !line.starts_with("info:")
                && !line.starts_with("  hint:")
                && !line.starts_with("  paths:")
            {
                assert!(
                    line.starts_with("      "),
                    "unindented wrap: {line:?}\n{compact}"
                );
            }
        }

        let mut verbose_out = Vec::new();
        render_human_with(&mut verbose_out, &problems, None, true, cfg).unwrap();
        let verbose = String::from_utf8(verbose_out).unwrap();
        assert!(verbose.contains("\"f6\""), "{verbose}");
        assert!(!verbose.contains("(+1 more)"), "{verbose}");
        assert!(
            verbose.contains("info: opaque-directory \"dir_a\""),
            "{verbose}"
        );
        assert!(
            verbose.contains("info: delete-pattern \"*.bak\""),
            "{verbose}"
        );
        assert!(verbose.contains("\n\ninfo: delete-pattern"), "{verbose}");
    }
}
