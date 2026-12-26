use crate::{
    format::{RenderConfig, Style, write_labeled},
    git,
    repo::{Repo, ensure_not_symlink, optional, read_gitfile_target, same_existing_path},
};
use anyhow::{Context as _, Result, ensure};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub(crate) struct StaleWorktree {
    pub id: OsString,
    pub admin_dir: PathBuf,
    pub target: PathBuf,
}

#[derive(Clone, Debug)]
pub(crate) enum OverlayWorktreeStatus {
    ReachableValid {
        id: OsString,
        gitfile: PathBuf,
    },
    ReachableBrokenExternal {
        id: OsString,
        overgit_dir: PathBuf,
    },
    ReachableInvalid {
        id: OsString,
        reason: String,
    },
    UnreachableLocked {
        id: OsString,
        reason: Option<String>,
    },
    UnreachableUnlocked {
        id: OsString,
        admin_dir: PathBuf,
        target: PathBuf,
    },
    InvalidAdminEntry {
        id: OsString,
        reason: String,
    },
}

pub(crate) fn resolve_overlay_common_dir(repo: &Repo) -> Result<PathBuf> {
    let overlay_dir = repo.overlay_dir();
    ensure_not_symlink(&overlay_dir)?;
    let meta = optional(fs::symlink_metadata(&overlay_dir))?
        .with_context(|| format!("missing overlay gitdir at {}", overlay_dir.display()))?;
    if meta.is_dir() {
        return Ok(overlay_dir.canonicalize()?);
    }
    if meta.is_file() {
        let target = read_gitfile_target(&overlay_dir)?;
        let target_meta = optional(fs::symlink_metadata(&target))?
            .with_context(|| format!("worktree admin directory {} is missing", target.display()))?;
        ensure!(
            target_meta.is_dir(),
            "invalid worktree admin directory {}",
            target.display()
        );
        let target = target.canonicalize()?;
        let commondir_file = target.join("commondir");
        ensure_not_symlink(&commondir_file)?;
        if let Some(common_meta) = optional(fs::symlink_metadata(&commondir_file))? {
            ensure!(
                common_meta.is_file(),
                "expected regular commondir file at {}",
                commondir_file.display()
            );
            let raw = fs::read(&commondir_file)?;
            let line = strip_eol(&raw);
            ensure!(
                !line.is_empty(),
                "empty commondir file at {}",
                commondir_file.display()
            );
            let rel = Path::new(OsStr::from_bytes(line));
            let resolved = if rel.is_absolute() {
                rel.to_path_buf()
            } else {
                target.join(rel)
            };
            ensure_not_symlink(&resolved)?;
            return Ok(resolved.canonicalize()?);
        }
        return Ok(target);
    }
    anyhow::bail!(
        "unsupported overlay metadata type at {}",
        overlay_dir.display()
    )
}

pub(crate) fn inspect_overlay_worktrees(
    common_git_dir: &Path,
) -> Result<Vec<OverlayWorktreeStatus>> {
    let worktrees_dir = common_git_dir.join("worktrees");
    ensure_not_symlink(&worktrees_dir)?;
    let Some(wt_meta) = optional(fs::symlink_metadata(&worktrees_dir))? else {
        return Ok(Vec::new());
    };
    ensure!(
        wt_meta.is_dir(),
        "invalid worktrees directory {}",
        worktrees_dir.display()
    );
    let mut entries = Vec::new();
    for entry in fs::read_dir(&worktrees_dir)? {
        entries.push(entry?);
    }
    entries.sort_by_key(fs::DirEntry::file_name);
    let mut statuses = Vec::with_capacity(entries.len());
    for entry in entries {
        statuses.push(classify_worktree_entry(&entry));
    }
    Ok(statuses)
}

fn classify_worktree_entry(entry: &fs::DirEntry) -> OverlayWorktreeStatus {
    let id = entry.file_name();
    let admin_dir = entry.path();
    let meta = match fs::symlink_metadata(&admin_dir) {
        Ok(meta) => meta,
        Err(error) => {
            return OverlayWorktreeStatus::InvalidAdminEntry {
                id,
                reason: format!(
                    "cannot inspect admin entry {}: {error}",
                    admin_dir.display()
                ),
            };
        }
    };
    if !meta.is_dir() {
        return OverlayWorktreeStatus::InvalidAdminEntry {
            id,
            reason: format!(
                "admin entry {} is not a regular directory",
                admin_dir.display()
            ),
        };
    }

    let (locked, lock_reason) = match read_lock_state(&admin_dir) {
        Ok(state) => state,
        Err(error) => {
            let reason = format!("cannot inspect lock file for {}: {error:#}", id.display());
            return OverlayWorktreeStatus::InvalidAdminEntry { id, reason };
        }
    };

    let target = match read_admin_gitdir_raw(&admin_dir.join("gitdir")) {
        Ok(target) => target,
        Err(error) => {
            return OverlayWorktreeStatus::InvalidAdminEntry {
                id,
                reason: format!("{error:#}"),
            };
        }
    };

    if let Some(parent) = target.parent() {
        match fs::symlink_metadata(parent) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if locked {
                    OverlayWorktreeStatus::UnreachableLocked {
                        id,
                        reason: lock_reason,
                    }
                } else {
                    OverlayWorktreeStatus::UnreachableUnlocked {
                        id,
                        admin_dir,
                        target,
                    }
                }
            }
            Err(err) => OverlayWorktreeStatus::InvalidAdminEntry {
                id,
                reason: format!(
                    "cannot inspect parent directory {}: {err}",
                    parent.display()
                ),
            },
            Ok(_) => match fs::symlink_metadata(&target) {
                Ok(target_meta) => classify_reachable_entry(id, &admin_dir, &target, &target_meta),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    OverlayWorktreeStatus::ReachableInvalid {
                        id,
                        reason: format!(
                            "gitfile {} is missing while directory {} still exists",
                            target.display(),
                            parent.display()
                        ),
                    }
                }
                Err(error) => OverlayWorktreeStatus::InvalidAdminEntry {
                    id,
                    reason: format!("cannot inspect gitfile {}: {error}", target.display()),
                },
            },
        }
    } else {
        match fs::symlink_metadata(&target) {
            Ok(target_meta) => classify_reachable_entry(id, &admin_dir, &target, &target_meta),
            Err(error) => OverlayWorktreeStatus::InvalidAdminEntry {
                id,
                reason: format!("cannot inspect gitfile {}: {error}", target.display()),
            },
        }
    }
}

fn classify_reachable_entry(
    id: OsString,
    admin_dir: &Path,
    target: &Path,
    target_meta: &fs::Metadata,
) -> OverlayWorktreeStatus {
    if target_meta.file_type().is_symlink() {
        return OverlayWorktreeStatus::ReachableInvalid {
            id,
            reason: format!("gitfile {} is a symlink", target.display()),
        };
    }
    if !target_meta.is_file() {
        return OverlayWorktreeStatus::ReachableInvalid {
            id,
            reason: format!("gitfile {} is not a regular file", target.display()),
        };
    }
    let linked_target = match read_gitfile_target(target) {
        Ok(linked_target) => linked_target,
        Err(error) => {
            return OverlayWorktreeStatus::ReachableInvalid {
                id,
                reason: format!("gitfile {} is invalid: {error:#}", target.display()),
            };
        }
    };
    match same_existing_path(&linked_target, admin_dir) {
        Ok(true) => {}
        Ok(false) => {
            return OverlayWorktreeStatus::ReachableInvalid {
                id,
                reason: format!(
                    "gitfile {} does not point back to {}",
                    target.display(),
                    admin_dir.display()
                ),
            };
        }
        Err(error) => {
            return OverlayWorktreeStatus::ReachableInvalid {
                id,
                reason: format!("cannot verify gitfile {}: {error:#}", target.display()),
            };
        }
    }
    let canonical_target = match target.canonicalize() {
        Ok(canonical) => canonical,
        Err(error) => {
            return OverlayWorktreeStatus::ReachableInvalid {
                id,
                reason: format!("cannot resolve gitfile {}: {error}", target.display()),
            };
        }
    };
    if let Err(error) = ensure_not_symlink(&canonical_target) {
        return OverlayWorktreeStatus::ReachableInvalid {
            id,
            reason: format!("gitfile {} is invalid: {error:#}", target.display()),
        };
    }
    if let Some(overgit_dir) = canonical_target
        .parent()
        .filter(|parent| parent.file_name() == Some(OsStr::new(".overgit")))
    {
        match is_broken_external_checkout(admin_dir, overgit_dir) {
            Ok(true) => {
                return OverlayWorktreeStatus::ReachableBrokenExternal {
                    id,
                    overgit_dir: overgit_dir.to_path_buf(),
                };
            }
            Ok(false) => {}
            Err(error) => {
                return OverlayWorktreeStatus::ReachableInvalid {
                    id,
                    reason: format!(
                        "cannot inspect checkout at {}: {error:#}",
                        overgit_dir.display()
                    ),
                };
            }
        }
    }
    OverlayWorktreeStatus::ReachableValid {
        id,
        gitfile: canonical_target,
    }
}

fn read_lock_state(admin_dir: &Path) -> Result<(bool, Option<String>)> {
    let locked_path = admin_dir.join("locked");
    let Some(meta) = optional(fs::symlink_metadata(&locked_path))? else {
        return Ok((false, None));
    };
    let reason = if meta.is_file() {
        fs::read_to_string(&locked_path)
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    } else {
        None
    };
    Ok((true, reason))
}

fn strip_eol(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

fn read_admin_gitdir_raw(admin_gitdir: &Path) -> Result<PathBuf> {
    ensure_not_symlink(admin_gitdir)?;
    let meta = optional(fs::symlink_metadata(admin_gitdir))?
        .with_context(|| format!("missing worktree gitdir at {}", admin_gitdir.display()))?;
    ensure!(
        meta.is_file(),
        "expected regular worktree gitdir at {}",
        admin_gitdir.display()
    );
    let bytes = fs::read(admin_gitdir)?;
    let line = strip_eol(&bytes);
    ensure!(
        !line.is_empty(),
        "empty worktree gitdir at {}",
        admin_gitdir.display()
    );
    let target = Path::new(OsStr::from_bytes(line));
    Ok(if target.is_absolute() {
        target.to_path_buf()
    } else {
        admin_gitdir
            .parent()
            .context("worktree gitdir has no parent")?
            .join(target)
    })
}

fn is_broken_external_checkout(admin_dir: &Path, overgit_dir: &Path) -> Result<bool> {
    let manifest = overgit_dir.join("manifest.json");
    ensure_not_symlink(&manifest)?;
    if manifest.try_exists()? {
        return Ok(false);
    }
    let nested_dir = overgit_dir.join(".overgit");
    let nested_manifest = nested_dir.join("manifest.json");
    let has_nested_manifest = matches!(
        optional(fs::symlink_metadata(&nested_dir))?,
        Some(meta) if meta.is_dir()
    ) && matches!(
        optional(fs::symlink_metadata(&nested_manifest))?,
        Some(meta) if !meta.file_type().is_symlink()
    );
    if has_nested_manifest {
        return Ok(true);
    }
    let mut cmd = git::command(overgit_dir);
    cmd.env("GIT_DIR", admin_dir)
        .args(["config", "--get", "core.worktree"]);
    let output = git::output(&mut cmd, None)?;
    let worktree_points_to_overgit = if output.status.code() == Some(1) {
        true
    } else {
        git::check(&output)?;
        let configured = git::text(output.stdout)?;
        admin_dir.join(configured).canonicalize().ok().as_ref()
            == overgit_dir.canonicalize().ok().as_ref()
    };
    Ok(worktree_points_to_overgit)
}

fn verify_still_stale_unlocked(entry: &StaleWorktree) -> Result<()> {
    let meta = fs::symlink_metadata(&entry.admin_dir)
        .with_context(|| format!("cannot inspect {}", entry.admin_dir.display()))?;
    ensure!(
        meta.is_dir(),
        "worktree admin entry {} is no longer a regular directory",
        entry.admin_dir.display()
    );
    ensure!(
        optional(fs::symlink_metadata(entry.admin_dir.join("locked")))?.is_none(),
        "worktree {} became locked; refusing to prune",
        entry.id.display()
    );
    let current_target = read_admin_gitdir_raw(&entry.admin_dir.join("gitdir"))?;
    ensure!(
        current_target == entry.target,
        "worktree {} changed target; refusing to prune",
        entry.id.display()
    );
    let parent = entry
        .target
        .parent()
        .with_context(|| format!("gitfile {} has no parent directory", entry.target.display()))?;
    match fs::symlink_metadata(parent) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| {
            format!(
                "cannot verify parent directory {} for worktree {}",
                parent.display(),
                entry.id.display()
            )
        }),
        Ok(_) => match fs::symlink_metadata(&entry.target) {
            Ok(_) => anyhow::bail!(
                "worktree {} is now reachable at {}; refusing to prune",
                entry.id.display(),
                entry.target.display()
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => anyhow::bail!(
                "parent directory {} still exists for worktree {}; refusing to prune",
                parent.display(),
                entry.id.display()
            ),
            Err(error) => Err(error).with_context(|| {
                format!(
                    "cannot verify target {} for worktree {}",
                    entry.target.display(),
                    entry.id.display()
                )
            }),
        },
    }
}

pub(crate) fn prune_stale_unlocked(
    common_git_dir: &Path,
    stale: &[StaleWorktree],
) -> Result<Vec<OsString>> {
    if stale.is_empty() {
        return Ok(Vec::new());
    }
    let worktrees_dir = common_git_dir.join("worktrees");
    ensure_not_symlink(&worktrees_dir)?;
    for entry in stale {
        verify_still_stale_unlocked(entry)?;
    }
    for entry in stale {
        fs::remove_dir_all(&entry.admin_dir).with_context(|| {
            format!("cannot remove stale worktree {}", entry.admin_dir.display())
        })?;
    }
    if let Err(err) = fs::remove_dir(&worktrees_dir)
        && !matches!(
            err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
        )
    {
        return Err(err).with_context(|| {
            format!(
                "cannot remove empty worktrees directory {}",
                worktrees_dir.display()
            )
        });
    }
    Ok(stale.iter().map(|entry| entry.id.clone()).collect())
}

fn render_locked_entries(
    out: &mut impl Write,
    cfg: RenderConfig,
    locked: &[(OsString, Option<String>)],
) -> io::Result<()> {
    for (idx, (id, reason)) in locked.iter().enumerate() {
        if idx > 0 {
            writeln!(out)?;
        }
        let detail = reason.as_deref().map_or_else(
            || "unlock it before pruning".to_owned(),
            |text| format!("{text}; unlock it before pruning"),
        );
        write_labeled(
            out,
            cfg,
            "",
            "skipped:",
            Style::Warning,
            &format!(
                "locked overlay worktree {:?}: {detail}",
                id.to_string_lossy()
            ),
        )?;
        write_labeled(
            out,
            cfg,
            "  ",
            "hint:",
            Style::Hint,
            "unlock with overgit git worktree unlock <path> or remove its lock file, then retry overgit worktree prune",
        )?;
    }
    Ok(())
}

pub fn prune(repo: &Repo, dry_run: bool) -> Result<i32> {
    ensure!(
        !repo.has_conflicting_overlay_dirs(),
        "both .overgit/gitdir and legacy .overgit/.git exist; run overgit doctor before pruning"
    );
    repo.require_overlay()?;
    let _lock = (!dry_run).then(|| repo.lock()).transpose()?;
    let common_git_dir = resolve_overlay_common_dir(repo)?;
    let statuses = inspect_overlay_worktrees(&common_git_dir)?;
    let mut stale_unlocked = Vec::new();
    let mut locked = Vec::new();
    for status in statuses {
        match status {
            OverlayWorktreeStatus::UnreachableUnlocked {
                id,
                admin_dir,
                target,
            } => stale_unlocked.push(StaleWorktree {
                id,
                admin_dir,
                target,
            }),
            OverlayWorktreeStatus::UnreachableLocked { id, reason } => {
                locked.push((id, reason));
            }
            OverlayWorktreeStatus::InvalidAdminEntry { .. }
            | OverlayWorktreeStatus::ReachableValid { .. }
            | OverlayWorktreeStatus::ReachableBrokenExternal { .. }
            | OverlayWorktreeStatus::ReachableInvalid { .. } => {}
        }
    }

    let quiet = crate::QUIET.load(std::sync::atomic::Ordering::Relaxed);
    let cfg = RenderConfig::stdout();
    let mut out = io::stdout().lock();

    if !quiet {
        render_locked_entries(&mut out, cfg, &locked)?;
    }

    if stale_unlocked.is_empty() {
        if !quiet && locked.is_empty() {
            writeln!(out, "no stale overlay worktrees to prune")?;
        }
        return Ok(0);
    }

    if dry_run {
        if !quiet {
            if !locked.is_empty() {
                writeln!(out)?;
            }
            for entry in &stale_unlocked {
                write_labeled(
                    &mut out,
                    cfg,
                    "",
                    "info:",
                    Style::Info,
                    &format!(
                        "would prune stale overlay worktree {:?}",
                        entry.id.to_string_lossy()
                    ),
                )?;
            }
        }
        return Ok(4);
    }

    let pruned = prune_stale_unlocked(&common_git_dir, &stale_unlocked)?;
    if !quiet {
        if !locked.is_empty() {
            writeln!(out)?;
        }
        for id in pruned {
            write_labeled(
                &mut out,
                cfg,
                "",
                "fixed:",
                Style::Success,
                &format!("pruned stale overlay worktree {:?}", id.to_string_lossy()),
            )?;
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::{
        OverlayWorktreeStatus, StaleWorktree, inspect_overlay_worktrees,
        is_broken_external_checkout, prune_stale_unlocked, read_lock_state, render_locked_entries,
        verify_still_stale_unlocked,
    };
    use crate::{format::RenderConfig, git};
    use anyhow::{Context as _, Result};
    use std::{ffi::OsString, fs, os::unix::fs::symlink, path::Path};

    fn write_admin_entry(common: &Path, name: &str, target: &Path) -> Result<std::path::PathBuf> {
        let admin_dir = common.join("worktrees").join(name);
        fs::create_dir_all(&admin_dir)?;
        fs::write(admin_dir.join("gitdir"), format!("{}\n", target.display()))?;
        Ok(admin_dir)
    }

    #[test]
    fn inspect_classifies_non_directory_admin_entry_and_parent_or_target_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let common = dir.path().join("common");
        let worktrees = common.join("worktrees");
        fs::create_dir_all(&worktrees)?;

        // Regular file in worktrees/ is not a regular directory.
        fs::write(worktrees.join("a-file"), b"not a dir\n")?;

        // Grandparent is a regular file -> symlink_metadata(parent) returns NotADirectory.
        let grandparent_blocker = dir.path().join("grandparent-file");
        fs::write(&grandparent_blocker, b"blocker\n")?;
        write_admin_entry(
            &common,
            "b-parent-err",
            &grandparent_blocker.join("child/gitdir"),
        )?;

        // Parent is a regular file -> symlink_metadata(parent) is Ok, symlink_metadata(target) returns NotADirectory.
        let parent_blocker = dir.path().join("parent-file");
        fs::write(&parent_blocker, b"blocker\n")?;
        write_admin_entry(&common, "c-target-err", &parent_blocker.join("gitdir"))?;

        // Parent directory exists, gitfile is missing -> ReachableInvalid (not InvalidAdminEntry).
        let existing_parent = dir.path().join("existing-parent");
        fs::create_dir(&existing_parent)?;
        write_admin_entry(
            &common,
            "d-missing-gitfile",
            &existing_parent.join("gitdir"),
        )?;

        let statuses = inspect_overlay_worktrees(&common)?;
        assert_eq!(statuses.len(), 4);

        match &statuses[0] {
            OverlayWorktreeStatus::InvalidAdminEntry { id, reason } => {
                assert_eq!(id, "a-file");
                assert!(reason.contains("is not a regular directory"), "{reason}");
            }
            other => anyhow::bail!("expected InvalidAdminEntry for a-file, got {other:?}"),
        }
        match &statuses[1] {
            OverlayWorktreeStatus::InvalidAdminEntry { id, reason } => {
                assert_eq!(id, "b-parent-err");
                assert!(
                    reason.contains("cannot inspect parent directory"),
                    "{reason}"
                );
            }
            other => anyhow::bail!("expected InvalidAdminEntry for b-parent-err, got {other:?}"),
        }
        match &statuses[2] {
            OverlayWorktreeStatus::InvalidAdminEntry { id, reason } => {
                assert_eq!(id, "c-target-err");
                assert!(reason.contains("cannot inspect gitfile"), "{reason}");
            }
            other => anyhow::bail!("expected InvalidAdminEntry for c-target-err, got {other:?}"),
        }
        match &statuses[3] {
            OverlayWorktreeStatus::ReachableInvalid { id, reason } => {
                assert_eq!(id, "d-missing-gitfile");
                assert!(reason.contains("is missing while directory"), "{reason}");
            }
            other => {
                anyhow::bail!("expected ReachableInvalid for d-missing-gitfile, got {other:?}")
            }
        }
        Ok(())
    }

    #[test]
    fn read_lock_state_handles_regular_whitespace_symlink_and_directory_locks() -> Result<()> {
        let dir = tempfile::tempdir()?;

        let unlocked = dir.path().join("unlocked");
        fs::create_dir(&unlocked)?;
        assert_eq!(read_lock_state(&unlocked)?, (false, None));

        let with_reason = dir.path().join("with-reason");
        fs::create_dir(&with_reason)?;
        fs::write(with_reason.join("locked"), b"  offline \n")?;
        assert_eq!(
            read_lock_state(&with_reason)?,
            (true, Some("offline".to_owned()))
        );

        let whitespace = dir.path().join("whitespace");
        fs::create_dir(&whitespace)?;
        fs::write(whitespace.join("locked"), b"   \n\t ")?;
        assert_eq!(read_lock_state(&whitespace)?, (true, None));

        let empty = dir.path().join("empty");
        fs::create_dir(&empty)?;
        fs::write(empty.join("locked"), b"")?;
        assert_eq!(read_lock_state(&empty)?, (true, None));

        let target_reason = dir.path().join("outside-reason");
        fs::write(&target_reason, b"do not read\n")?;
        let symlinked = dir.path().join("symlinked");
        fs::create_dir(&symlinked)?;
        symlink(&target_reason, symlinked.join("locked"))?;
        assert_eq!(read_lock_state(&symlinked)?, (true, None));

        let dir_lock = dir.path().join("dir-lock");
        fs::create_dir_all(dir_lock.join("locked"))?;
        assert_eq!(read_lock_state(&dir_lock)?, (true, None));
        Ok(())
    }

    #[test]
    fn is_broken_external_checkout_checks_manifest_nested_layout_and_core_worktree() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let base_worktree = dir.path().join("base");
        let overgit_dir = base_worktree.join(".overgit");
        fs::create_dir_all(&overgit_dir)?;
        let admin_dir = dir.path().join("admin");
        git::run(dir.path(), ["init", "--bare", &admin_dir.to_string_lossy()])?;

        // 1. manifest.json present -> not broken.
        fs::write(overgit_dir.join("manifest.json"), b"{}\n")?;
        assert!(!is_broken_external_checkout(&admin_dir, &overgit_dir)?);
        fs::remove_file(overgit_dir.join("manifest.json"))?;

        // 2. core.worktree unset (exit code 1) -> broken.
        assert!(is_broken_external_checkout(&admin_dir, &overgit_dir)?);

        // 3. core.worktree pointing to base worktree (not overgit_dir) -> not broken.
        git::checked(
            git::command(&overgit_dir).env("GIT_DIR", &admin_dir).args([
                "config",
                "core.worktree",
                &base_worktree.to_string_lossy(),
            ]),
            None,
        )?;
        assert!(!is_broken_external_checkout(&admin_dir, &overgit_dir)?);

        // 4. .overgit/.overgit exists WITHOUT manifest.json and core.worktree -> base -> not broken.
        let nested_dir = overgit_dir.join(".overgit");
        fs::create_dir(&nested_dir)?;
        assert!(!is_broken_external_checkout(&admin_dir, &overgit_dir)?);

        // 5. .overgit/.overgit/manifest.json is a symlink -> not treated as nested manifest.
        let outside_manifest = dir.path().join("outside-manifest.json");
        fs::write(&outside_manifest, b"{}\n")?;
        symlink(&outside_manifest, nested_dir.join("manifest.json"))?;
        assert!(!is_broken_external_checkout(&admin_dir, &overgit_dir)?);
        fs::remove_file(nested_dir.join("manifest.json"))?;

        // 6. .overgit/.overgit/manifest.json is a regular file -> broken even if core.worktree -> base.
        fs::write(nested_dir.join("manifest.json"), b"{}\n")?;
        assert!(is_broken_external_checkout(&admin_dir, &overgit_dir)?);
        fs::remove_dir_all(&nested_dir)?;

        // 7. .overgit/.overgit is a symlink to a directory with manifest.json -> ignored.
        let outside_nested = dir.path().join("outside-nested");
        fs::create_dir(&outside_nested)?;
        fs::write(outside_nested.join("manifest.json"), b"{}\n")?;
        symlink(&outside_nested, &nested_dir)?;
        assert!(!is_broken_external_checkout(&admin_dir, &overgit_dir)?);
        fs::remove_file(&nested_dir)?;

        // 8. core.worktree pointing directly to overgit_dir -> broken.
        git::checked(
            git::command(&overgit_dir).env("GIT_DIR", &admin_dir).args([
                "config",
                "core.worktree",
                &overgit_dir.to_string_lossy(),
            ]),
            None,
        )?;
        assert!(is_broken_external_checkout(&admin_dir, &overgit_dir)?);
        Ok(())
    }

    #[test]
    fn verify_and_prune_refuse_changed_state_and_preserve_admin_dir() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let common = dir.path().join("common");
        let missing_parent = dir.path().join("missing-wt/.overgit");
        let target = missing_parent.join("gitdir");
        let admin_dir = write_admin_entry(&common, "stale", &target)?;
        let entry = StaleWorktree {
            id: OsString::from("stale"),
            admin_dir: admin_dir.clone(),
            target: target.clone(),
        };

        // Baseline: genuinely stale and unlocked passes verification.
        verify_still_stale_unlocked(&entry)?;

        // 1. Entry became locked -> Err, admin_dir preserved.
        fs::write(admin_dir.join("locked"), b"busy\n")?;
        let err = prune_stale_unlocked(&common, std::slice::from_ref(&entry))
            .err()
            .context("expected locked entry to fail")?;
        assert!(err.to_string().contains("became locked"), "{err:#}");
        assert!(admin_dir.exists());
        fs::remove_file(admin_dir.join("locked"))?;

        // 2. gitdir target changed -> Err, admin_dir preserved.
        let other_target = dir.path().join("other-wt/.overgit/gitdir");
        fs::write(
            admin_dir.join("gitdir"),
            format!("{}\n", other_target.display()),
        )?;
        let err = prune_stale_unlocked(&common, std::slice::from_ref(&entry))
            .err()
            .context("expected changed target to fail")?;
        assert!(err.to_string().contains("changed target"), "{err:#}");
        assert!(admin_dir.exists());
        fs::write(admin_dir.join("gitdir"), format!("{}\n", target.display()))?;

        // 3. Parent directory reappeared without gitfile -> Err, admin_dir preserved.
        fs::create_dir_all(&missing_parent)?;
        let err = prune_stale_unlocked(&common, std::slice::from_ref(&entry))
            .err()
            .context("expected reappeared parent to fail")?;
        assert!(
            err.to_string().contains("parent directory")
                && err.to_string().contains("still exists"),
            "{err:#}"
        );
        assert!(admin_dir.exists());

        // 4. Target gitfile reappeared -> Err, admin_dir preserved.
        fs::write(&target, b"gitdir: /somewhere\n")?;
        let err = prune_stale_unlocked(&common, std::slice::from_ref(&entry))
            .err()
            .context("expected reappeared target to fail")?;
        assert!(err.to_string().contains("is now reachable"), "{err:#}");
        assert!(admin_dir.exists());
        fs::remove_dir_all(dir.path().join("missing-wt"))?;

        // 5. Parent non-NotFound error (grandparent is a regular file) -> Err, admin_dir preserved.
        let grandparent = dir.path().join("missing-wt");
        fs::write(&grandparent, b"file\n")?;
        let err = prune_stale_unlocked(&common, std::slice::from_ref(&entry))
            .err()
            .context("expected parent inspection error to fail")?;
        assert!(
            err.to_string().contains("cannot verify parent directory"),
            "{err:#}"
        );
        assert!(admin_dir.exists());
        fs::remove_file(&grandparent)?;

        // 6. Target non-NotFound error (parent is a regular file) -> Err, admin_dir preserved.
        fs::create_dir_all(&grandparent)?;
        fs::write(&missing_parent, b"file\n")?;
        let err = prune_stale_unlocked(&common, std::slice::from_ref(&entry))
            .err()
            .context("expected target inspection error to fail")?;
        assert!(err.to_string().contains("cannot verify target"), "{err:#}");
        assert!(admin_dir.exists());
        fs::remove_dir_all(&grandparent)?;

        // 7. Admin entry replaced by a regular file -> Err, preserved.
        let file_admin = common.join("worktrees/not-dir");
        fs::write(&file_admin, b"file\n")?;
        let file_entry = StaleWorktree {
            id: OsString::from("not-dir"),
            admin_dir: file_admin.clone(),
            target: target.clone(),
        };
        let err = verify_still_stale_unlocked(&file_entry)
            .err()
            .context("expected non-dir admin entry to fail")?;
        assert!(
            err.to_string().contains("no longer a regular directory"),
            "{err:#}"
        );
        assert!(file_admin.exists());
        fs::remove_file(&file_admin)?;

        // 8. Clean stale entry is pruned and empty worktrees/ directory is removed.
        let pruned = prune_stale_unlocked(&common, std::slice::from_ref(&entry))?;
        assert_eq!(pruned, vec![OsString::from("stale")]);
        assert!(!admin_dir.exists());
        assert!(!common.join("worktrees").exists());
        Ok(())
    }

    #[test]
    fn render_locked_entries_separates_multiple_entries_without_leading_blank_line() -> Result<()> {
        let cfg = RenderConfig {
            width: 120,
            color: false,
        };

        let mut single = Vec::new();
        render_locked_entries(
            &mut single,
            cfg,
            &[(OsString::from("wt-a"), Some("offline".to_owned()))],
        )?;
        let single_text = String::from_utf8(single)?;
        assert!(!single_text.starts_with('\n'), "{single_text:?}");
        assert!(!single_text.contains("\n\n"), "{single_text:?}");
        assert!(
            single_text.contains(
                "skipped: locked overlay worktree \"wt-a\": offline; unlock it before pruning\n"
            ),
            "{single_text:?}"
        );

        let mut pair = Vec::new();
        render_locked_entries(
            &mut pair,
            cfg,
            &[
                (OsString::from("wt-a"), Some("offline".to_owned())),
                (OsString::from("wt-b"), None),
            ],
        )?;
        let pair_text = String::from_utf8(pair)?;
        assert!(!pair_text.starts_with('\n'), "{pair_text:?}");
        let blocks: Vec<&str> = pair_text.split("\n\n").collect();
        assert_eq!(blocks.len(), 2, "{pair_text:?}");
        assert!(blocks[0].contains("\"wt-a\": offline;"), "{pair_text:?}");
        assert!(
            blocks[1].contains("\"wt-b\": unlock it before pruning"),
            "{pair_text:?}"
        );
        Ok(())
    }
}
