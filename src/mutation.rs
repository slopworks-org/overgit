use crate::{
    model::{MANIFEST, Snapshot, WorkingFiles, parents, validate_path},
    repo::{Repo, atomic_write, ensure_not_symlink, leaf_metadata},
};
use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Before {
    version: u32,
    head: Option<String>,
    #[serde(default)]
    head_ref: Option<String>,
    index: Option<Snapshot>,
    shared_indexes: BTreeMap<String, Snapshot>,
    indexed: BTreeMap<String, Snapshot>,
    manifest: Option<Snapshot>,
    exclude: Option<Snapshot>,
    detached: Option<Snapshot>,
    work: WorkingFiles,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    directories: BTreeMap<String, bool>,
    flags: BTreeMap<String, Option<u8>>,
}

pub fn pending(repo: &Repo) -> bool {
    repo.local("mutation.json").exists()
}
pub fn assert_clear(repo: &Repo) -> Result<()> {
    ensure!(
        !pending(repo),
        "an interrupted local mutation needs recovery; run overgit doctor --fix before changing the overlay"
    );
    Ok(())
}
fn raw(path: &Path) -> Result<Option<Snapshot>> {
    ensure_not_symlink(path)?;
    Ok(crate::repo::optional_bytes(path)?.map(Snapshot::regular))
}
fn capture(repo: &Repo, paths: &[String], index: &Path) -> Result<Before> {
    let repo = &repo.with_layout(paths);
    ensure!(
        !index.with_extension("lock").exists(),
        "overlay Git index is locked"
    );
    // A native Git process can stage unrelated work while we read blobs. Keep the
    // raw index and its payloads from one generation, including during rollback.
    for _ in 0..2 {
        let before = capture_generation(repo, paths, index)?;
        if raw(index)? == before.index {
            return Ok(before);
        }
    }
    bail!("overlay index changed during snapshot; retry")
}
fn capture_generation(repo: &Repo, paths: &[String], index: &Path) -> Result<Before> {
    let raw_index = raw(index)?;
    let shared_indexes = shared_indexes(index, |path| {
        Ok(crate::repo::optional_bytes(path)?.map(Snapshot::regular))
    })?;
    let indexed = repo.overlay_snapshots(false)?.collect::<Result<_>>()?;
    let mut work = BTreeMap::new();
    let mut flags = BTreeMap::new();
    let flag_bytes = repo.flag_bytes(None)?;
    let base_flags: BTreeMap<_, _> = crate::git::flag_records(&flag_bytes).collect();
    for path in paths {
        work.insert(path.clone(), repo.work(path)?);
        flags.insert(path.clone(), base_flags.get(path.as_str()).copied());
    }
    Ok(Before {
        version: 1,
        head: repo.head(true)?,
        head_ref: Some(repo.overlay_head_ref()?),
        index: raw_index,
        shared_indexes,
        indexed,
        manifest: raw(&repo.root.join(MANIFEST))?,
        exclude: raw(&repo.common.join("info/exclude"))?,
        detached: raw(&repo.local("detached.json"))?,
        directories: directory_state(repo, work.keys())?,
        work,
        flags,
    })
}
pub fn run<T>(repo: &Repo, paths: &[String], change: impl FnOnce() -> Result<T>) -> Result<T> {
    assert_clear(repo)?;
    let index = repo.index_path(true)?;
    GitIndexLock::clear_stale(&index)?;
    let result = {
        let _refs = repo.hold_overlay_head()?;
        let before = capture(repo, paths, &index)?;
        crate::repo::write_json(&repo.local("mutation.json"), &before)?;
        change()
    };
    match result {
        Ok(value) => { fs::remove_file(repo.local("mutation.json"))?; Ok(value) }
        Err(error) => match recover(repo) {
            Ok(()) => Err(error.context("local mutation failed and was rolled back")),
            Err(recovery) => Err(error.context(format!("recovery is incomplete ({recovery:#}); original bytes remain in .overgit/local/mutation.json; run overgit doctor --fix after removing the obstruction"))),
        },
    }
}
fn restore_raw(path: &Path, wanted: Option<&Snapshot>) -> Result<()> {
    let current = raw(path)?;
    if current.as_ref() == wanted {
        return Ok(());
    }
    if let Some(wanted) = wanted {
        atomic_write(path, &wanted.data)?;
    } else if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}
pub fn recover(repo: &Repo) -> Result<()> {
    struct InvalidateOnDrop<'a>(&'a Repo);
    impl Drop for InvalidateOnDrop<'_> {
        fn drop(&mut self) {
            self.0.invalidate_all();
        }
    }
    let _invalidate = InvalidateOnDrop(repo);
    let state: Before = crate::repo::read_json(&repo.local("mutation.json"))?;
    let index = repo.index_path(true)?;
    let _index_guard = GitIndexLock::acquire(&index)?;
    let _refs = repo.hold_overlay_head()?;
    let original_files = state
        .manifest
        .as_ref()
        .and_then(|s| serde_json::from_slice::<crate::model::Manifest>(&s.data).ok())
        .filter(|m| m.has_masks() && m.validate().is_ok())
        .map(|m| repo.managed_files(&m))
        .transpose()?
        .unwrap_or_default();
    let repo = &repo.with_layout(state.work.keys().chain(original_files.keys()));
    ensure!(state.version == 1, "unsupported mutation recovery version");
    ensure!(
        repo.head(true)? == state.head
            && (state.head_ref.is_none() || Some(repo.overlay_head_ref()?) == state.head_ref),
        "overlay HEAD changed after the interrupted operation; preserve mutation.json and restore it manually"
    );
    repo.validate_work(&state.work)?;
    ensure!(
        state.flags.keys().eq(state.work.keys()),
        "base flags do not match the journaled paths"
    );
    // Files previously absent from the base index must remain untracked from
    // the membership check through restoration of their working bytes.
    let base_guard = state
        .flags
        .values()
        .any(Option::is_none)
        .then(|| GitIndexLock::acquire(&repo.index_path(false)?))
        .transpose()?;
    let flag_bytes = repo.flag_bytes(None)?;
    let current_paths: std::collections::BTreeSet<_> = crate::git::flag_records(&flag_bytes)
        .map(|(path, _)| path)
        .collect();
    let mut flag_updates = Vec::new();
    for (path, flag) in &state.flags {
        if !current_paths.contains(path.as_str()) {
            continue;
        }
        let Some(flag) = flag else {
            bail!(
                "base started tracking {path:?} while recovery was pending; resolve it explicitly"
            );
        };
        flag_updates.push((path.as_str(), (*flag).into()));
    }
    restore_shared_indexes(
        &index,
        state
            .shared_indexes
            .iter()
            .map(|(name, value)| (name, &value.data)),
    )?;
    repo.restore_objects(&state.indexed)?;
    recover_work(repo, &state.work, &state.directories)?;
    restore_raw(&index, state.index.as_ref())?;
    restore_raw(&repo.root.join(MANIFEST), state.manifest.as_ref())?;
    restore_raw(&repo.local("detached.json"), state.detached.as_ref())?;
    // The exclude file is shared by sibling worktrees. Preserve its current unmanaged
    // bytes and regenerate the union, rather than restoring a stale whole-file copy.
    let protection = recovery_protection(repo, &state)?;
    let exclude = crate::ops::exclude_bytes(repo, Some(&protection), !repo.detached())?;
    repo.protect(&exclude)?;
    repo.set_base_flags(flag_updates, base_guard.as_ref())?;
    fs::remove_file(repo.local("mutation.json"))?;
    Ok(())
}
pub(crate) fn directory_state<'a>(
    repo: &Repo,
    paths: impl IntoIterator<Item = &'a String>,
) -> Result<BTreeMap<String, bool>> {
    let mut directories = BTreeMap::new();
    for path in paths {
        for dir in parents(path) {
            if !directories.contains_key(dir) {
                directories.insert(
                    dir.to_owned(),
                    leaf_metadata(&repo.root, dir)?.is_some_and(|m| m.is_dir()),
                );
            }
        }
    }
    Ok(directories)
}

pub(crate) fn recover_work(
    repo: &Repo,
    work: &WorkingFiles,
    directories: &BTreeMap<String, bool>,
) -> Result<()> {
    for dir in directories.keys() {
        validate_path(dir)?;
        let prefix = format!("{dir}/");
        ensure!(
            work.range(prefix.clone()..)
                .next()
                .is_some_and(|(p, _)| p.starts_with(&prefix)),
            "unrelated directory in recovery snapshot {dir:?}"
        );
    }
    let mut leaves: Vec<_> = work.iter().collect();
    leaves.sort_by_key(|(path, value)| (value.is_some(), !Path::new(path).ends_with(".gitignore")));
    {
        let target = repo.for_replacement_pass(work.keys().map(String::as_str));
        for (path, value) in leaves {
            let current = match target.work(path) {
                // Older recovery restores could journal an absent path whose invalid
                // filename was masked by a missing parent. There are no original bytes
                // to restore there. Keep any created directories rather than deleting
                // unjournaled content, and finish recovering the remaining state.
                Err(error)
                    if value.is_none()
                        && error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                            error.kind() == std::io::ErrorKind::InvalidFilename
                        }) =>
                {
                    continue;
                }
                other => other?,
            };
            if current != *value {
                target.restore_rollback_leaf(path, value.as_ref())?;
            }
        }
    }
    // Recreate empty directories that a mask pruned. Remove newly created parents
    // bottom-up, leaving later untracked files and directories with contents alone.
    for (dir, existed) in directories {
        if *existed && leaf_metadata(&repo.root, dir)?.is_none() {
            fs::create_dir(repo.safe_path(dir)?)?;
        }
    }
    for (dir, existed) in directories.iter().rev() {
        if !*existed && leaf_metadata(&repo.root, dir)?.is_some_and(|m| m.is_dir()) {
            match fs::remove_dir(repo.safe_path(dir)?) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

/// Sync and pull publish the manifest and overlay index only after all original
/// working files and directories are back in place.
pub(crate) fn restore_checkout(
    repo: &Repo,
    index: &Path,
    manifest: &Snapshot,
    index_bytes: &[u8],
    work: &WorkingFiles,
    directories: &BTreeMap<String, bool>,
) -> Result<()> {
    let path = repo.root.join(MANIFEST);
    recover_work(repo, work, directories)?;
    atomic_write(&path, &manifest.data)?;
    atomic_write(index, index_bytes)
}

pub(crate) struct GitIndexLock {
    index: PathBuf,
    _file: fs::File,
}
impl GitIndexLock {
    pub(crate) fn copy_index(&self) -> Result<(tempfile::NamedTempFile, PathBuf)> {
        let scratch =
            tempfile::NamedTempFile::new_in(self.index.parent().context("index has no parent")?)?;
        fs::copy(&self.index, scratch.path())?;
        Ok((scratch, self.index.clone()))
    }
    fn clear_stale(index: &Path) -> Result<()> {
        let witness = index.with_file_name("overgit-index-guard");
        let lock = index.with_file_name("index.lock");
        if let (Ok(ours), Ok(held)) = (fs::symlink_metadata(witness), fs::symlink_metadata(lock))
            && (ours.dev(), ours.ino()) == (held.dev(), held.ino())
        {
            drop(Self::acquire(index)?);
        }
        Ok(())
    }
    pub(crate) fn acquire(index: &Path) -> Result<Self> {
        let path = index.with_file_name("index.lock");
        ensure_not_symlink(&path)?;
        // A killed process leaves Git's lock name behind. A private hard link
        // identifies our inode, and its advisory lock distinguishes a live owner.
        let witness = index.with_file_name("overgit-index-guard");
        ensure_not_symlink(&witness)?;
        let file = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&witness)?;
        file.try_lock()
            .context("another overgit index guard is active")?;
        if let Err(error) = fs::hard_link(&witness, &path) {
            let ours = file.metadata()?;
            if error.kind() != std::io::ErrorKind::AlreadyExists
                || !fs::symlink_metadata(&path)
                    .is_ok_and(|m| (m.dev(), m.ino()) == (ours.dev(), ours.ino()))
            {
                return Err(error)
                    .with_context(|| format!("cannot acquire Git index lock {}", path.display()));
            }
        }
        Ok(Self {
            index: index.to_owned(),
            _file: file,
        })
    }
}
impl Drop for GitIndexLock {
    fn drop(&mut self) {
        let path = self.index.with_file_name("index.lock");
        if let Err(error) = fs::remove_file(&path) {
            eprintln!(
                "cannot remove recovery index lock {} ({error})",
                path.display()
            );
        }
    }
}

fn recovery_protection(repo: &Repo, state: &Before) -> Result<crate::model::Manifest> {
    let manifest = if let Ok(manifest) = repo.manifest() {
        manifest
    } else {
        let reader = repo.for_inspection();
        let mut manifest = crate::model::Manifest::default();
        for path in state
            .indexed
            .keys()
            .filter(|path| path.as_str() != MANIFEST)
        {
            if crate::model::validate_path(path).is_ok() {
                let base = reader.indexed(path, false)?;
                manifest
                    .entries
                    .insert(path.clone(), crate::model::Entry::owned(base));
            }
        }
        manifest.validate()?;
        manifest
    };
    Ok(manifest)
}
pub fn shared_indexes<T>(
    index: &Path,
    read: impl Fn(&Path) -> Result<Option<T>>,
) -> Result<BTreeMap<String, T>> {
    let mut snapshots = BTreeMap::new();
    for entry in fs::read_dir(index.parent().context("index has no parent")?)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && name.starts_with("sharedindex.")
        {
            ensure_not_symlink(&entry.path())?;
            if let Some(snapshot) = read(&entry.path())? {
                snapshots.insert(name.to_owned(), snapshot);
            }
        }
    }
    Ok(snapshots)
}

pub fn restore_shared_indexes<'a>(
    index: &Path,
    snapshots: impl IntoIterator<Item = (&'a String, &'a Vec<u8>)>,
) -> Result<()> {
    let directory = index.parent().context("index has no parent")?;
    for (name, bytes) in snapshots {
        ensure!(
            name.starts_with("sharedindex.") && !name.contains('/'),
            "invalid shared index snapshot name"
        );
        let path = directory.join(name);
        ensure_not_symlink(&path)?;
        if !path.try_exists()? {
            atomic_write(&path, bytes)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{GitIndexLock, recover, recover_work};
    use crate::{
        bootstrap, git,
        model::{Manifest, Snapshot},
        ops,
        repo::Repo,
    };
    use anyhow::Result;
    use std::{
        collections::BTreeMap, fs, os::unix::fs::PermissionsExt as _, path::PathBuf,
        process::Command,
    };

    fn test_repo() -> Result<(tempfile::TempDir, Repo)> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git::run(root, ["init", "-b", "main"])?;
        git::run(root, ["config", "user.name", "Test"])?;
        git::run(root, ["config", "user.email", "test@example.com"])?;
        git::run(root, ["commit", "--allow-empty", "-m", "init"])?;
        let repo = Repo::discover(root)?;
        fs::create_dir_all(repo.overlay_dir())?;
        let protection = ops::exclude_bytes(&repo, Some(&Manifest::default()), true)?;
        repo.protect(&protection)?;
        git::checked(
            repo.overlay_cmd()
                .args(["init", "--initial-branch", "main"]),
            None,
        )?;
        bootstrap::configure(&repo)?;
        repo.overlay(["config", "user.name", "Test"])?;
        repo.overlay(["config", "user.email", "test@example.com"])?;
        repo.save_manifest(&Manifest::default())?;
        crate::commit::initialize(&repo)?;
        let repo = Repo::discover(root)?;
        Ok((dir, repo))
    }

    #[test]
    fn recover_invalidates_repo_caches_on_drop() -> Result<()> {
        let (_dir, repo) = test_repo()?;
        git::checked(
            repo.base_cmd().args(["config", "test.cache", "before"]),
            None,
        )?;
        git::checked(
            repo.overlay_cmd().args(["config", "test.cache", "before"]),
            None,
        )?;
        repo.invalidate_all();
        assert_eq!(repo.config_get(false, "test.cache")?, Some("before".into()));
        assert_eq!(repo.config_get(true, "test.cache")?, Some("before".into()));
        let index_before = repo.cached_base_index()?;

        // Mutate underlying Git state directly so Repo's cached values go stale.
        git::checked(
            repo.base_cmd().args(["config", "test.cache", "after"]),
            None,
        )?;
        git::checked(
            repo.overlay_cmd().args(["config", "test.cache", "after"]),
            None,
        )?;
        fs::write(repo.root.join("extra"), b"extra\n")?;
        git::checked(repo.base_cmd().args(["add", "extra"]), None)?;

        assert!(recover(&repo).is_err());
        assert_eq!(repo.config_get(false, "test.cache")?, Some("after".into()));
        assert_eq!(repo.config_get(true, "test.cache")?, Some("after".into()));
        assert_ne!(&*repo.cached_base_index()?, &*index_before);
        Ok(())
    }

    #[test]
    fn recover_work_restores_gitignore_before_sibling_files() -> Result<()> {
        let (_dir, repo) = test_repo()?;
        fs::create_dir_all(repo.root.join("a/blocked/child"))?;
        fs::create_dir_all(repo.root.join("z"))?;
        let work = BTreeMap::from([
            (
                "a/blocked".to_owned(),
                Some(Snapshot::regular(b"blocked\n".to_vec())),
            ),
            (
                "z/.gitignore".to_owned(),
                Some(Snapshot::regular(b"ignored\n".to_vec())),
            ),
        ]);
        assert!(recover_work(&repo, &work, &BTreeMap::new()).is_err());
        assert_eq!(fs::read(repo.root.join("z/.gitignore"))?, b"ignored\n");
        Ok(())
    }

    #[test]
    fn recover_work_skips_only_absent_invalid_filename_errors() -> Result<()> {
        let (_dir, repo) = test_repo()?;
        let long_name = "a".repeat(300);

        // Absent legacy entry with InvalidFilename is skipped while valid entries recover.
        let absent_long = BTreeMap::from([
            (long_name.clone(), None),
            (
                "ok".to_owned(),
                Some(Snapshot::regular(b"restored\n".to_vec())),
            ),
        ]);
        recover_work(&repo, &absent_long, &BTreeMap::new())?;
        assert_eq!(fs::read(repo.root.join("ok"))?, b"restored\n");

        // Present entry with InvalidFilename must fail rather than being skipped.
        let present_long =
            BTreeMap::from([(long_name, Some(Snapshot::regular(b"must-fail\n".to_vec())))]);
        assert!(recover_work(&repo, &present_long, &BTreeMap::new()).is_err());

        // Absent entry with a non-InvalidFilename error must also fail.
        fs::write(repo.root.join("blocker"), b"file\n")?;
        let blocked_absent = BTreeMap::from([("blocker/child".to_owned(), None)]);
        assert!(recover_work(&repo, &blocked_absent, &BTreeMap::new()).is_err());
        Ok(())
    }

    #[test]
    fn recover_work_propagates_non_empty_unrelated_remove_dir_errors() -> Result<()> {
        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                drop(fs::set_permissions(
                    &self.0,
                    fs::Permissions::from_mode(0o755),
                ));
            }
        }
        let uid = Command::new("id").arg("-u").output()?;
        if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
            return Ok(());
        }
        let (_dir, repo) = test_repo()?;
        let parent = repo.root.join("parent");
        let child = parent.join("child");
        fs::create_dir_all(&child)?;

        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555))?;
        let _restore = RestoreMode(parent);

        let work = BTreeMap::from([("parent/child/removed".to_owned(), None)]);
        let directories = BTreeMap::from([("parent/child".to_owned(), false)]);
        assert!(recover_work(&repo, &work, &directories).is_err());
        assert!(child.is_dir());
        Ok(())
    }

    #[test]
    fn clear_stale_removes_only_matching_witness_inode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let index = dir.path().join("index");
        let witness = dir.path().join("overgit-index-guard");
        let lock = dir.path().join("index.lock");

        fs::write(&witness, b"")?;
        fs::hard_link(&witness, &lock)?;
        GitIndexLock::clear_stale(&index)?;
        assert!(!lock.exists());

        fs::write(&lock, b"foreign")?;
        GitIndexLock::clear_stale(&index)?;
        assert_eq!(fs::read(&lock)?, b"foreign");
        Ok(())
    }
}
