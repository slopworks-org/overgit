use crate::{
    format::{RenderConfig, Style, write_labeled},
    repo::{Repo, ensure_not_symlink, optional},
};
use anyhow::{Context as _, Result, ensure};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
};

struct StaleWorktree {
    id: OsString,
    admin_dir: PathBuf,
    target: PathBuf,
}

fn read_lock_state(admin_dir: &Path) -> Result<(bool, Option<String>)> {
    let locked_path = admin_dir.join("locked");
    let Some(meta) = optional(fs::symlink_metadata(&locked_path))? else {
        return Ok((false, None));
    };
    let reason = meta
        .is_file()
        .then(|| fs::read_to_string(&locked_path).ok())
        .flatten()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    Ok((true, reason))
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
    let line = bytes
        .strip_suffix(b"\n")
        .unwrap_or(&bytes)
        .strip_suffix(b"\r")
        .unwrap_or_else(|| bytes.strip_suffix(b"\n").unwrap_or(&bytes));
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

type LockedWorktree = (OsString, Option<String>);

fn inspect_stale(common_git_dir: &Path) -> Result<(Vec<StaleWorktree>, Vec<LockedWorktree>)> {
    let worktrees_dir = common_git_dir.join("worktrees");
    ensure_not_symlink(&worktrees_dir)?;
    let Some(wt_meta) = optional(fs::symlink_metadata(&worktrees_dir))? else {
        return Ok((Vec::new(), Vec::new()));
    };
    ensure!(
        wt_meta.is_dir(),
        "invalid worktrees directory {}",
        worktrees_dir.display()
    );
    let mut entries: Vec<_> = fs::read_dir(&worktrees_dir)?.collect::<io::Result<_>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    let (mut stale, mut locked) = (Vec::new(), Vec::new());
    for entry in entries {
        let admin_dir = entry.path();
        if !fs::symlink_metadata(&admin_dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let Ok((is_locked, reason)) = read_lock_state(&admin_dir) else {
            continue;
        };
        let Ok(target) = read_admin_gitdir_raw(&admin_dir.join("gitdir")) else {
            continue;
        };
        let Some(parent) = target.parent() else {
            continue;
        };
        if matches!(fs::symlink_metadata(parent), Err(err) if err.kind() == io::ErrorKind::NotFound)
        {
            let id = entry.file_name();
            if is_locked {
                locked.push((id, reason));
            } else {
                stale.push(StaleWorktree {
                    id,
                    admin_dir,
                    target,
                });
            }
        }
    }
    Ok((stale, locked))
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
    ensure!(
        read_admin_gitdir_raw(&entry.admin_dir.join("gitdir"))? == entry.target,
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

fn prune_stale_unlocked(common_git_dir: &Path, stale: &[StaleWorktree]) -> Result<Vec<OsString>> {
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

pub fn prune(repo: &Repo, dry_run: bool) -> Result<i32> {
    repo.require_overlay()?;
    let _lock = (!dry_run).then(|| repo.lock()).transpose()?;
    repo.metadata_safe()?;
    let common_git_dir = repo.overlay_common()?;
    let (stale_unlocked, locked) = inspect_stale(&common_git_dir)?;
    let quiet = crate::QUIET.load(std::sync::atomic::Ordering::Relaxed);
    let cfg = RenderConfig::stdout();
    let mut out = io::stdout().lock();

    if !quiet {
        for (idx, (id, reason)) in locked.iter().enumerate() {
            if idx > 0 {
                writeln!(out)?;
            }
            let detail = reason.as_deref().map_or_else(
                || "unlock it before pruning".to_owned(),
                |text| format!("{text}; unlock it before pruning"),
            );
            write_labeled(
                &mut out,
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
                &mut out,
                cfg,
                "  ",
                "hint:",
                Style::Hint,
                "unlock with overgit git worktree unlock <path> or remove its lock file, then retry overgit worktree prune",
            )?;
        }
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
    use super::*;

    #[test]
    fn prune_stale_rechecks_lock_target_and_reachability() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let common = dir.path().join("common");
        let target = dir.path().join("gone/.overgit/gitdir");
        let admin = common.join("worktrees/stale");
        fs::create_dir_all(&admin)?;
        fs::write(admin.join("gitdir"), format!("{}\n", target.display()))?;
        let entry = StaleWorktree {
            id: OsString::from("stale"),
            admin_dir: admin.clone(),
            target: target.clone(),
        };
        fs::write(admin.join("locked"), "busy\n")?;
        assert!(prune_stale_unlocked(&common, std::slice::from_ref(&entry)).is_err());
        fs::remove_file(admin.join("locked"))?;

        fs::create_dir_all(target.parent().context("parent")?)?;
        assert!(prune_stale_unlocked(&common, std::slice::from_ref(&entry)).is_err());
        fs::write(&target, "gitdir: x\n")?;
        assert!(prune_stale_unlocked(&common, std::slice::from_ref(&entry)).is_err());
        fs::remove_dir_all(dir.path().join("gone"))?;

        assert_eq!(
            prune_stale_unlocked(&common, std::slice::from_ref(&entry))?,
            vec![OsString::from("stale")]
        );
        assert!(!admin.exists());
        Ok(())
    }
}
