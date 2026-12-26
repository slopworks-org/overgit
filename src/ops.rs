use crate::{
    inspection::OverlayReader,
    model::{Entry, Kind, MANIFEST, Manifest, Snapshot},
    repo::Repo,
};
use anyhow::{Context as _, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::{ffi::OsStringExt as _, fs::MetadataExt as _},
    path::{Path, PathBuf},
};
use unicode_normalization::UnicodeNormalization as _;

const BEGIN: &str = "# overgit begin";
const END: &str = "# overgit end";

pub fn worktree_roots(repo: &Repo) -> Result<Vec<PathBuf>> {
    repo.cached_worktree_roots(|| {
        let bytes = repo.base(["worktree", "list", "--porcelain", "-z"])?;
        let mut roots = Vec::new();
        for field in bytes.split(|byte| *byte == 0) {
            if let Some(path) = field.strip_prefix(b"worktree ") {
                roots.push(PathBuf::from(std::ffi::OsString::from_vec(path.to_vec())));
            }
        }
        Ok(roots)
    })
}
fn ignore_pattern(path: &str) -> Result<String> {
    ensure!(
        !path.contains('\n') && !path.ends_with('\r'),
        "added path {path:?} cannot be represented by an exact Git ignore pattern"
    );
    let mut pattern = String::from("/");
    for character in path.chars() {
        if "\\*?[]!# ".contains(character) {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    Ok(pattern)
}
fn assert_reserved_alias_safe(root: &Path, path: &str, alias: &str) -> Result<()> {
    if path == alias {
        return Ok(());
    }
    let Some(aliased) = crate::repo::leaf_metadata(root, alias)? else {
        return Ok(());
    };
    let original = crate::repo::leaf_metadata(root, path)?;
    ensure!(
        original.is_some_and(
            |metadata| metadata.dev() == aliased.dev() && metadata.ino() == aliased.ino()
        ),
        "cannot reserve normalized alias {alias:?} for {path:?}; a distinct file already exists"
    );
    // Equal inodes can still be distinct hardlink entries. Check the parents and
    // actual directory listing before treating two spellings as the same entry.
    let original_path = root.join(path);
    let alias_path = root.join(alias);
    let parent = original_path.parent().context("path has no parent")?;
    let alias_parent = alias_path.parent().context("alias has no parent")?;
    let parent_metadata = fs::metadata(parent)?;
    let alias_parent_metadata = fs::metadata(alias_parent)?;
    ensure!(
        parent_metadata.dev() == alias_parent_metadata.dev()
            && parent_metadata.ino() == alias_parent_metadata.ino(),
        "cannot reserve distinct normalized alias {alias:?} for {path:?}"
    );
    let name = original_path
        .file_name()
        .and_then(|name| name.to_str())
        .context("invalid filename")?;
    let identity = crate::model::path_identity(name);
    let mut entries = 0;
    for entry in fs::read_dir(parent)? {
        if entry?
            .file_name()
            .to_str()
            .is_some_and(|name| crate::model::path_identity(name) == identity)
        {
            entries += 1;
        }
    }
    ensure!(
        entries == 1,
        "cannot reserve distinct normalized directory entry {alias:?} for {path:?}"
    );
    Ok(())
}

// An anchored positive entry in info/exclude wins unless a directory ignore
// file re-includes the path. Evaluate such rules in the proposed layout with
// Git itself, before exposing a working file or altering shared exclusions.
fn check_directory_excludes(
    root: &Path,
    protected: &BTreeSet<String>,
    ignore_changes: &BTreeMap<&str, Option<&Snapshot>>,
    excludes: &[u8],
) -> Result<()> {
    let mut names = BTreeSet::from([".gitignore".to_owned()]);
    for path in protected {
        names.extend(crate::model::parents(path).map(|p| format!("{p}/.gitignore")));
    }
    let mut rules = BTreeMap::new();
    for name in names {
        let data = match ignore_changes.get(name.as_str()) {
            Some(Some(value)) if value.mode != "120000" => value.data.clone(),
            None if crate::repo::leaf_metadata(root, &name)?.is_some_and(|m| m.is_file()) => {
                fs::read(root.join(&name))?
            }
            _ => continue,
        };
        rules.insert(name, data);
    }
    if !rules.values().any(|data| {
        data.strip_prefix(b"\xef\xbb\xbf")
            .unwrap_or(data)
            .split(|c| *c == b'\n')
            .any(|line| line.starts_with(b"!"))
    }) {
        return Ok(());
    }
    let shadow = tempfile::tempdir()?;
    let tree = shadow.path();
    crate::git::run(tree, ["init", "-q", "--template="])?;
    fs::create_dir_all(tree.join(".git/info"))?;
    fs::write(tree.join(".git/info/exclude"), excludes)?;
    fs::create_dir(tree.join(".overgit"))?;
    for (name, data) in rules {
        let path = tree.join(name);
        fs::create_dir_all(path.parent().context("ignore file has no parent")?)?;
        fs::write(path, data)?;
    }
    let ignore_case = crate::git::text(crate::git::run(
        root,
        [
            "config",
            "--type=bool",
            "--default=false",
            "--get",
            "core.ignoreCase",
        ],
    )?)?;
    let mut input = Vec::new();
    for path in protected {
        input.extend_from_slice(b"./");
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    let mut check = crate::git::command(tree);
    check
        .env_remove("GIT_LITERAL_PATHSPECS")
        .args(["-c", &format!("core.ignoreCase={ignore_case}")]);
    let global = crate::git::output(
        crate::git::command(root).args([
            "config",
            "--null",
            "--path",
            "--get",
            "core.excludesFile",
        ]),
        None,
    )?;
    if global.status.code() != Some(1) {
        crate::git::check(&global)?;
        let value = global
            .stdout
            .strip_suffix(&[0])
            .context("invalid excludes file setting")?;
        let mut setting = std::ffi::OsString::from("core.excludesFile=");
        if !value.is_empty() {
            setting.push(root.join(std::ffi::OsString::from_vec(value.to_owned())));
        }
        check.arg("-c").arg(setting);
    }
    let out = crate::git::output(
        check.args(["check-ignore", "--no-index", "-z", "--stdin"]),
        Some(&input),
    )?;
    if out.status.code() != Some(1) {
        crate::git::check(&out)?;
    }
    let ignored: BTreeSet<_> = crate::git::records(&out.stdout).collect();
    for path in crate::git::records(&input) {
        ensure!(
            ignored.contains(path),
            ".gitignore re-includes protected path {:?}; edit the ignore rule first",
            String::from_utf8_lossy(path)
        );
    }
    Ok(())
}

pub fn exclude_bytes(repo: &Repo, desired: Option<&Manifest>, mounted: bool) -> Result<Vec<u8>> {
    projected_excludes_with_index(
        repo,
        desired,
        mounted,
        &BTreeMap::new(),
        None,
        &BTreeSet::new(),
    )
}
pub fn exclude_bytes_with_extra(
    repo: &Repo,
    desired: Option<&Manifest>,
    mounted: bool,
    extra_untracked: &BTreeSet<String>,
) -> Result<Vec<u8>> {
    projected_excludes_with_index(
        repo,
        desired,
        mounted,
        &BTreeMap::new(),
        None,
        extra_untracked,
    )
}
fn unmanaged_excludes(repo: &Repo) -> Result<Vec<u8>> {
    let path = repo.common.join("info/exclude");
    crate::repo::ensure_not_symlink(&path)?;
    let old = crate::repo::optional_bytes(&path)?.unwrap_or_default();
    let mut unmanaged = Vec::new();
    let mut managed = false;
    for line in old.split_inclusive(|byte| *byte == b'\n') {
        let marker = line.strip_suffix(b"\n").unwrap_or(line);
        let marker = marker.strip_suffix(b"\r").unwrap_or(marker);
        if marker == BEGIN.as_bytes() {
            ensure!(
                !managed,
                "nested overgit exclude block; repair info/exclude manually"
            );
            managed = true;
        } else if marker == END.as_bytes() {
            ensure!(
                managed,
                "orphan overgit exclude end; repair info/exclude manually"
            );
            managed = false;
        } else if !managed {
            unmanaged.extend_from_slice(line);
        }
    }
    ensure!(
        !managed,
        "unterminated overgit exclude block; repair info/exclude manually"
    );
    Ok(unmanaged)
}
fn projected_excludes_with_index(
    repo: &Repo,
    desired: Option<&Manifest>,
    mounted: bool,
    ignore_changes: &BTreeMap<&str, Option<&Snapshot>>,
    current_base_index: Option<&BTreeMap<String, (String, String)>>,
    extra_untracked: &BTreeSet<String>,
) -> Result<Vec<u8>> {
    let mut unmanaged = unmanaged_excludes(repo)?;
    let mut additions = BTreeSet::new();
    let mut worktrees = Vec::new();
    for root in worktree_roots(repo)? {
        let mut protected = BTreeSet::from([".overgit".to_owned()]);
        let manifest = if root == repo.root {
            if !mounted {
                worktrees.push((root, protected));
                continue;
            }
            match desired {
                Some(manifest) => std::borrow::Cow::Borrowed(manifest),
                None => std::borrow::Cow::Owned(repo.manifest()?),
            }
        } else {
            let local = root.join(".overgit/local/detached.json");
            if local.exists() {
                worktrees.push((root, protected));
                continue;
            }
            let path = root.join(MANIFEST);
            if !path.exists() {
                continue;
            }
            crate::repo::ensure_not_symlink(&root.join(".overgit"))?;
            crate::repo::ensure_not_symlink(&path)?;
            std::borrow::Cow::Owned(crate::repo::read_json::<Manifest>(&path)?)
        };
        manifest.validate()?;
        let owned_index;
        let base_index = if root == repo.root {
            if let Some(index) = current_base_index {
                index
            } else {
                owned_index = repo.index(false)?;
                &owned_index
            }
        } else {
            owned_index = repo.sibling_base_index(&root)?;
            &owned_index
        };
        ensure!(
            !base_index
                .keys()
                .any(|p| Path::new(p).starts_with(".overgit")),
            "base index tracks reserved overlay metadata"
        );
        for (path, entry) in &manifest.entries {
            let untracked = entry.kind == Kind::Add
                || (entry.kind != Kind::Delete && !base_index.contains_key(path));
            for alias in [path.clone(), path.nfc().collect(), path.nfd().collect()] {
                if untracked || &alias != path {
                    assert_reserved_alias_safe(&root, path, &alias)?;
                    additions.insert(ignore_pattern(&alias)?);
                    protected.insert(alias);
                }
            }
        }
        if root == repo.root {
            for path in extra_untracked {
                if !base_index.contains_key(path) {
                    for alias in [path.clone(), path.nfc().collect(), path.nfd().collect()] {
                        assert_reserved_alias_safe(&root, path, &alias)?;
                        additions.insert(ignore_pattern(&alias)?);
                        protected.insert(alias);
                    }
                }
            }
        }
        worktrees.push((root, protected));
    }
    if !unmanaged.is_empty() && !unmanaged.ends_with(b"\n") {
        unmanaged.push(b'\n');
    }
    unmanaged.extend_from_slice(BEGIN.as_bytes());
    unmanaged.extend_from_slice(b"\n/.overgit/\n");
    for addition in additions {
        unmanaged.extend_from_slice(addition.as_bytes());
        unmanaged.push(b'\n');
    }
    unmanaged.extend_from_slice(END.as_bytes());
    unmanaged.push(b'\n');
    let unchanged = BTreeMap::new();
    for (root, protected) in worktrees {
        let rules = if root == repo.root {
            ignore_changes
        } else {
            &unchanged
        };
        check_directory_excludes(&root, &protected, rules, &unmanaged)?;
    }
    Ok(unmanaged)
}
pub fn excludes(repo: &Repo) -> Result<bool> {
    let text = exclude_bytes(repo, None, !repo.detached())?;
    if repo.excludes_match(&text) {
        return Ok(false);
    }
    repo.protect(&text)?;
    Ok(true)
}
fn walk(
    repo: &Repo,
    relative: &str,
    files: &mut BTreeSet<String>,
    gitlinks: &BTreeSet<String>,
) -> Result<()> {
    let absolute = if relative.is_empty() {
        repo.root.clone()
    } else {
        repo.safe_path(relative)?
    };
    let meta = fs::symlink_metadata(&absolute)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        files.insert(relative.to_owned());
        return Ok(());
    }
    if !relative.is_empty() && absolute.join(".git").exists() {
        return Ok(());
    }
    for entry in fs::read_dir(absolute)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF-8 filenames are unsupported"))?;
        if crate::model::reserved(&name, relative.is_empty()) {
            continue;
        }
        let path = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        if gitlinks.contains(path.as_str())
            || (entry.file_type()?.is_dir() && entry.path().join(".git").exists())
        {
            continue;
        }
        walk(repo, &path, files, gitlinks)?;
    }
    Ok(())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddMode {
    Auto,
    Override,
    Replace,
}

fn resolve_add_entry(
    mode: AddMode,
    previous: Option<&Entry>,
    masked: bool,
    base: Option<Snapshot>,
) -> Entry {
    let replace_or_add = || {
        if base.is_some() {
            Entry::replace()
        } else {
            Entry::owned(None)
        }
    };
    match mode {
        AddMode::Replace => replace_or_add(),
        AddMode::Override => match previous {
            Some(prev) if prev.kind == Kind::Override => Entry::owned(prev.base.clone()),
            Some(prev) if prev.kind == Kind::Delete => Entry::owned(prev.base.clone().or(base)),
            _ => Entry::owned(base),
        },
        AddMode::Auto => match previous {
            Some(prev) => match prev.kind {
                Kind::Delete | Kind::Replace => replace_or_add(),
                Kind::Override | Kind::Add => Entry::owned(prev.base.clone()),
            },
            None if masked && base.is_some() => Entry::replace(),
            None => Entry::owned(base),
        },
    }
}

pub fn add(repo: &Repo, inputs: &[PathBuf], _force: bool, mode: AddMode) -> Result<i32> {
    repo.require_mounted()?;
    let mut paths = BTreeSet::new();
    let gitlinks = repo.gitlinks()?;
    for input in inputs {
        walk(repo, &repo.relative_path(input)?, &mut paths, gitlinks)?;
    }
    let mut manifest = repo.manifest()?;
    let indexed = repo.index(true)?;
    let mut content = Vec::new();
    for path in paths {
        let identity = crate::model::path_identity(&path);
        ensure!(
            indexed
                .keys()
                .all(|saved| saved == &path || crate::model::path_identity(saved) != identity),
            "ambiguous path {path:?}; use the existing overlay index spelling"
        );
        repo.staged_base_safe(&path)?;
        let value = repo
            .work(&path)?
            .with_context(|| format!("missing file {path:?}"))?;
        let base = repo.indexed(&path, false)?;
        if base.is_none() {
            ignore_pattern(&path)?;
        }
        let entry = resolve_add_entry(
            mode,
            manifest.entries.get(&path),
            manifest.is_masked(&path),
            base,
        );
        manifest.entries.insert(path.clone(), entry);
        content.push((path, value));
    }
    manifest.validate()?;
    if manifest.has_masks() {
        repo.managed_files(&manifest)?;
    }
    let protection = exclude_bytes(repo, Some(&manifest), true)?;
    let changed_paths: Vec<_> = content.iter().map(|(path, _)| path.clone()).collect();
    crate::mutation::run(repo, &changed_paths, || {
        repo.protect(&protection)?;
        repo.skip_many(content.iter().map(|(path, _)| path.as_str()), true)?;
        repo.stage_many(content.iter().map(|(path, value)| (path.as_str(), value)))?;
        repo.save_manifest(&manifest)
    })?;
    for path in changed_paths {
        crate::say!("owned {path:?}");
    }

    Ok(0)
}
#[derive(Clone, Copy)]
pub enum Removal {
    Whiteout,
    Untrack { all: bool, keep_file: bool },
}

fn select_removals(
    repo: &Repo,
    previous: &Manifest,
    inputs: &[PathBuf],
    patterns: &[String],
    action: Removal,
) -> Result<(Manifest, BTreeSet<String>)> {
    let mut manifest = previous.clone();
    let mut candidates: BTreeSet<_> = repo.managed_files(previous)?.into_keys().collect();
    if let Removal::Untrack { all: true, .. } = action {
        manifest.opaque.clear();
        manifest.patterns.clear();
        return Ok((manifest, candidates));
    }
    let remove = matches!(action, Removal::Whiteout);
    if remove {
        for pattern in patterns {
            crate::model::validate_pattern(pattern)?;
            manifest.patterns.insert(pattern.clone());
        }
        candidates.extend(repo.index(false)?.into_keys());
    } else {
        for pattern in patterns {
            ensure!(
                manifest.patterns.remove(pattern),
                "no matching pattern rule {pattern:?}"
            );
        }
    }
    let scopes: Vec<_> = inputs
        .iter()
        .map(|input| repo.relative_path(input))
        .collect::<Result<_>>()?;
    if !remove {
        manifest
            .opaque
            .retain(|dir| !scopes.iter().any(|scope| Path::new(dir).starts_with(scope)));
        candidates.retain(|path| manifest.entries.contains_key(path) || !manifest.is_masked(path));
    }
    let mut paths = BTreeSet::new();
    for pattern in patterns {
        for candidate in candidates.iter().filter(|p| {
            crate::model::matches_pattern(pattern, p)
                && if remove {
                    manifest
                        .entries
                        .get(*p)
                        .map_or(!previous.is_masked(p), |e| e.kind == Kind::Delete)
                } else {
                    !manifest.entries.contains_key(*p)
                }
        }) {
            paths.insert(candidate.clone());
        }
    }
    for path in scopes {
        let selected = |candidate: &str| Path::new(candidate).starts_with(&path);
        let mut directory = previous.opaque.iter().any(|dir| selected(dir));
        // managed_files already validated the masks being released, including
        // those with no remaining leaves below a new base file.
        if !path.is_empty() && (remove || !directory) {
            repo.safe_path(&path)?;
        }
        for candidate in candidates.iter().filter(|p| selected(p)) {
            directory |= *candidate != path;
            paths.insert(candidate.clone());
        }
        if !remove && !directory && !candidates.contains(&path) {
            if let Some(dir) = manifest.opaque_directory(&path) {
                anyhow::bail!("untrack opaque directory {dir:?} to expose base files at {path:?}");
            }
            if let Some(pattern) = manifest.matching_pattern(&path) {
                anyhow::bail!(
                    "untrack pattern {pattern:?} with --pattern to expose base files at {path:?}"
                );
            }
        }
        ensure!(
            directory || candidates.contains(&path),
            "no matching {} paths at {path:?}",
            if remove { "tracked or owned" } else { "owned" }
        );
        if remove && directory && !path.is_empty() {
            repo.assert_base_unstaged(&path)?;
            if manifest.opaque_directory(&path).is_none() {
                manifest.opaque.retain(|dir| !selected(dir));
                manifest.opaque.insert(path);
            }
        }
    }
    Ok((manifest, paths))
}

struct RemovalPlan {
    path: String,
    value: Option<Snapshot>,
    keep: bool,
}

fn build_removal_plans(
    repo: &Repo,
    previous: &Manifest,
    manifest: &mut Manifest,
    paths: BTreeSet<String>,
    indexed: &BTreeMap<String, (String, String)>,
    force: bool,
    action: Removal,
) -> Result<Vec<RemovalPlan>> {
    let untrack = matches!(action, Removal::Untrack { .. });
    let keep_file = matches!(
        action,
        Removal::Untrack {
            keep_file: true,
            ..
        }
    );
    let mut plans = Vec::new();
    let planner = monitors_disabled(repo).then(|| repo.for_inspection());
    let reader = planner.as_ref().unwrap_or(repo);
    for path in paths {
        reader.validate_leaf(&path)?;
        let prior = previous.entries.get(&path);
        let base = reader.indexed(&path, false)?;
        let overlay_staged = if indexed.contains_key(&path) {
            reader.indexed(&path, true)?
        } else {
            None
        };
        let masked = manifest.is_masked(&path);
        let keep = untrack
            && keep_file
            && (!masked || base.is_none())
            && prior.is_some_and(|entry| entry.kind == Kind::Add);
        let trust_overlay = prior.is_some_and(|entry| entry.kind != Kind::Delete);
        match reader.work(&path) {
            Ok(Some(work)) if !keep => {
                let clean = reader.is_clean_work(
                    &path,
                    &work,
                    overlay_staged.as_ref().or(base.as_ref()),
                    trust_overlay,
                )?;
                ensure!(
                    clean || force,
                    "uncommitted changes at {path:?}; commit them or use --force to overwrite"
                );
            }
            Ok(_) => {}
            Err(error) => {
                let absolute = reader.safe_path(&path)?;
                let is_obstruction = crate::repo::optional(fs::symlink_metadata(&absolute))?
                    .is_some_and(|m| m.is_dir() || (!m.is_file() && !m.file_type().is_symlink()));
                if is_obstruction && !keep {
                    ensure!(
                        force,
                        "directory obstruction at {path:?}; remove it or use --force to overwrite"
                    );
                } else {
                    return Err(error);
                }
            }
        }
        if !untrack {
            repo.staged_base_safe(&path)?;
        }
        let value = if untrack && !masked {
            base.clone()
        } else {
            None
        };
        let entry = if !untrack && !masked && base.is_some() {
            Some(Entry {
                kind: Kind::Delete,
                base: prior
                    .and_then(|entry| entry.base.clone())
                    .or_else(|| base.clone()),
            })
        } else {
            None
        };
        if let Some(entry) = entry {
            manifest.entries.insert(path.clone(), entry);
        } else {
            manifest.entries.remove(&path);
        }
        plans.push(RemovalPlan { path, value, keep });
    }
    Ok(plans)
}

pub fn remove(
    repo: &Repo,
    inputs: &[PathBuf],
    patterns: &[String],
    force: bool,
    action: Removal,
) -> Result<i32> {
    let untrack = matches!(action, Removal::Untrack { .. });
    repo.require_mounted()?;
    let previous = repo.manifest()?;
    let (mut manifest, paths) = select_removals(repo, &previous, inputs, patterns, action)?;
    if !untrack {
        repo.assert_patterns_unstaged(&manifest, patterns.iter().map(String::as_str))?;
    }
    if paths.is_empty() && manifest == previous {
        return Ok(0);
    }
    let repo = &repo.with_layout(repo.managed_files(&previous)?.keys().chain(&paths));
    let indexed = repo.index(true)?;
    let mut plans = build_removal_plans(
        repo,
        &previous,
        &mut manifest,
        paths,
        &indexed,
        force,
        action,
    )?;
    manifest.validate()?;
    let managed = repo.managed_files(&manifest)?;
    plans.sort_by_key(|plan| plan.value.is_some());
    let journal_paths: Vec<_> = plans
        .iter()
        .filter(|plan| repo.work(&plan.path).is_ok())
        .map(|plan| plan.path.clone())
        .collect();
    crate::mutation::run(repo, &journal_paths, || {
        let (hide, unhide): (Vec<_>, Vec<_>) = plans
            .iter()
            .map(|plan| plan.path.as_str())
            .partition(|path| managed.contains_key(*path));
        repo.skip_many(hide, true)?;
        let live_indexed = repo.index(true)?;
        let to_unstage: Vec<(usize, &str)> = plans
            .iter()
            .enumerate()
            .filter(|(_, plan)| live_indexed.contains_key(&plan.path))
            .map(|(index, plan)| (index, plan.path.as_str()))
            .collect();
        let unstaged_values =
            repo.restage_many(to_unstage.iter().map(|(_, path)| (*path, None)))?;
        let mut unstaged_by_plan: Vec<Option<Snapshot>> = vec![None; plans.len()];
        for ((index, _), saved) in to_unstage.into_iter().zip(unstaged_values) {
            unstaged_by_plan[index] = saved;
        }
        {
            let target = repo.for_replacement_pass(plans.iter().map(|plan| plan.path.as_str()));
            for (plan, unstaged) in plans.iter().zip(&unstaged_by_plan) {
                if !plan.keep {
                    let mask = if untrack { &previous } else { &manifest };
                    target.replace_managed(
                        mask,
                        &plan.path,
                        plan.value.as_ref(),
                        unstaged.as_ref(),
                        force,
                    )?;
                }
            }
        }
        repo.skip_many(unhide, false)?;
        repo.save_manifest(&manifest)?;
        repo.protect(&exclude_bytes(repo, Some(&manifest), true)?)
    })?;
    for plan in plans {
        crate::say!(
            "{} {:?}",
            if untrack { "untracked" } else { "removed" },
            plan.path
        );
    }
    report_mask_changes(repo, &previous, &manifest, untrack)?;
    Ok(0)
}

fn report_mask_changes(
    repo: &Repo,
    previous: &Manifest,
    manifest: &Manifest,
    untrack: bool,
) -> Result<()> {
    for dir in manifest.opaque.difference(&previous.opaque) {
        crate::say!("marked directory {dir:?} opaque");
    }
    for dir in previous.opaque.difference(&manifest.opaque) {
        if untrack {
            crate::say!("untracked opaque directory {dir:?}");
        } else {
            // A nested mask can outlive its last base file. There may be no
            // concrete leaves in the transaction to prune its empty parents.
            repo.prune_masked(manifest, dir)?;
        }
    }
    for pattern in manifest.patterns.difference(&previous.patterns) {
        crate::say!("added pattern {pattern:?}");
    }
    for pattern in previous.patterns.difference(&manifest.patterns) {
        crate::say!("untracked pattern {pattern:?}");
    }
    Ok(())
}

pub fn validate_overlay(repo: &Repo, manifest: &Manifest) -> Result<()> {
    verify_files(repo, manifest, false, monitors_disabled(repo)).map(|_| ())
}
/// Cloning validates the incoming payloads before publishing their manifest.
pub(crate) fn verify_index(repo: &Repo, manifest: &Manifest, installing: bool) -> Result<()> {
    verify_files(repo, manifest, installing, false).map(|_| ())
}

fn verify_files(repo: &Repo, manifest: &Manifest, installing: bool, bulk: bool) -> Result<bool> {
    let (unowned, whiteout, hint) = if installing {
        (
            "overlay tracks undeclared path",
            "overlay tracks a whiteout at",
            "",
        )
    } else {
        (
            "overlay index contains unowned file",
            "whiteout unexpectedly tracked by overlay at",
            "; run overgit doctor",
        )
    };
    let available = |path: &str| -> Result<()> {
        ensure!(
            repo.indexed(path, true)?.is_some(),
            "missing overlay content at {path:?}; recover the index from Git history"
        );
        Ok(())
    };
    let index = repo.index(true)?;
    for (path, (mode, _)) in &index {
        if path == MANIFEST {
            ensure!(
                installing || mode == "100644",
                "manifest must be a regular file"
            );
            continue;
        }
        if !installing {
            crate::model::validate_path(path)?;
        }
        let entry = manifest
            .entries
            .get(path)
            .with_context(|| format!("{unowned} {path:?}{hint}"))?;
        ensure!(entry.kind != Kind::Delete, "{whiteout} {path:?}{hint}");
        if installing {
            repo.validate_leaf(path)?;
        }
    }
    let mut batched = Vec::new();
    let mut batch = if bulk {
        OverlayReader::new(repo, manifest, &index).ok()
    } else {
        None
    };
    for (path, entry) in &manifest.entries {
        repo.validate_leaf(path)?;
        if entry.kind != Kind::Delete {
            if installing {
                ensure!(
                    index.contains_key(path),
                    "overlay content is missing for {path:?}"
                );
                if let Some(value) = repo.indexed(path, true)? {
                    value.validate()?;
                }
            } else if batch
                .as_mut()
                .is_some_and(|reader| reader.skip_blob().is_ok())
            {
                batched.push(path);
            } else {
                batch = None;
                available(path)?;
            }
        }
    }
    if batch.is_some_and(|reader| reader.finish().is_ok())
        && (batched.is_empty() || repo.index(true).is_ok_and(|current| current == index))
    {
        return Ok(true);
    }
    for path in batched {
        available(path)?;
    }
    Ok(false)
}

pub fn reconcile(repo: &Repo, dry_run: bool, force: bool) -> Result<bool> {
    repo.assert_idle()?;
    repo.assert_no_pull()?;
    let manifest = repo.manifest()?;
    mount(
        repo,
        &manifest,
        &repo.managed_files(&manifest)?,
        Some((dry_run, force)),
        force,
        true,
        &BTreeSet::new(),
    )
}
/// Pull supplies the exact layout already protected by its installation journal.
pub fn reconcile_pull(
    repo: &Repo,
    manifest: &Manifest,
    managed: &std::collections::BTreeMap<String, Kind>,
    force: bool,
    trust_overlay_head: bool,
    force_paths: &BTreeSet<String>,
) -> Result<bool> {
    repo.assert_idle()?;
    mount(
        repo,
        manifest,
        managed,
        None,
        force,
        trust_overlay_head,
        force_paths,
    )
}
/// No filters run while proving the clean prefix. Every file from the first
/// discrepancy onward gets the ordinary live planning and backup decisions.
fn clean_prefix(
    repo: &Repo,
    manifest: &Manifest,
    managed: &std::collections::BTreeMap<String, Kind>,
) -> Result<usize> {
    let open = || OverlayReader::new(repo, manifest, &repo.index(true)?);
    let Ok(mut reader) = open() else { return Ok(0) };
    let mut matched = 0;
    for (path, kind) in managed {
        repo.validate_leaf(path)?;
        let wanted = match kind {
            Kind::Delete => None,
            _ => match reader.next_blob() {
                Ok(value) => Some(value),
                Err(_) => return Ok(0),
            },
        };
        if !repo.work(path).is_ok_and(|work| work == wanted) {
            break;
        }
        matched += 1;
    }
    // A native writer can change refs, split indexes or packs independently
    // of the main index. Confirm Git's bytes before leaving file planning.
    if matched > 0
        && let Ok(observed) = reader.fingerprint()
        && open()
            .and_then(OverlayReader::fingerprint)
            .is_ok_and(|fresh| fresh == observed)
    {
        return Ok(matched);
    }
    Ok(0)
}

pub(crate) fn monitors_disabled(repo: &Repo) -> bool {
    [false, true].into_iter().all(|overlay| {
        repo.config_get(overlay, "core.fsmonitor")
            .is_ok_and(|v| v.is_none())
    })
}

type MountPlan<'a> = (&'a String, Option<Snapshot>, Option<Snapshot>);

#[derive(Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent mount planning flags"
)]
struct MountPlanOptions<'a> {
    monitors_off: bool,
    dry_run: bool,
    force: bool,
    trust_overlay_head: bool,
    force_paths: &'a BTreeSet<String>,
}

fn plan_mount_entries<'a>(
    repo: &Repo,
    manifest: &Manifest,
    managed: &'a std::collections::BTreeMap<String, Kind>,
    prefix: usize,
    hidden: &BTreeSet<String>,
    staged: &BTreeSet<String>,
    opts: MountPlanOptions<'_>,
) -> Result<Vec<MountPlan<'a>>> {
    let mut plans = Vec::new();
    let planner = opts.monitors_off.then(|| repo.for_inspection());
    let reader = planner.as_ref().unwrap_or(repo);
    for (path, kind) in managed.iter().skip(prefix) {
        let path_force = opts.force || opts.force_paths.contains(path);
        reader.validate_leaf(path)?;
        let wanted = reader.mounted_file(path, *kind)?;
        let (work, blocked) = match reader.work(path) {
            Ok(work) => (work, false),
            Err(error) => {
                let absolute = reader.safe_path(path)?;
                let is_obstruction = crate::repo::optional(fs::symlink_metadata(&absolute))?
                    .is_some_and(|m| m.is_dir() || (!m.is_file() && !m.file_type().is_symlink()));
                if is_obstruction {
                    ensure!(
                        path_force || opts.dry_run,
                        "directory obstruction at {path:?}; remove it or use --force to overwrite"
                    );
                    (None, true)
                } else {
                    return Err(error);
                }
            }
        };
        if blocked || work != wanted || !hidden.contains(path) {
            ensure!(
                !staged.contains(path),
                "base has staged changes at {path:?}; commit or unstage them before applying the mask"
            );
        }
        if blocked || work != wanted {
            let saved_clean = if let Some(ref current) = work {
                let base = reader.indexed(path, false)?;
                let fork_base = manifest.entries.get(path).and_then(|e| e.base.as_ref());
                let matches_fork = fork_base == Some(current);
                if !path_force
                    && !opts.dry_run
                    && !matches_fork
                    && !reader.is_clean_work(
                        path,
                        current,
                        base.as_ref(),
                        opts.trust_overlay_head,
                    )?
                {
                    anyhow::bail!(
                        "uncommitted changes at {path:?}; commit them or use --force to overwrite"
                    );
                }
                if matches_fork {
                    fork_base.cloned()
                } else if !path_force && !opts.dry_run {
                    Some(current.clone())
                } else {
                    base
                }
            } else {
                None
            };
            plans.push((path, wanted, saved_clean));
        }
    }
    Ok(plans)
}

fn apply_mount_plans(
    repo: &Repo,
    manifest: &Manifest,
    plans: &[MountPlan<'_>],
    force: bool,
    trust_overlay_head: bool,
    force_paths: &BTreeSet<String>,
) -> Result<()> {
    let target = repo.for_replacement_pass(plans.iter().map(|(path, ..)| path.as_str()));
    for (path, value, base) in plans {
        let path_force = force || force_paths.contains(*path);
        target.replace_managed_with_head_policy(
            manifest,
            path,
            value.as_ref(),
            base.as_ref(),
            path_force,
            trust_overlay_head,
        )?;
        crate::say!("applied {path:?}");
    }
    Ok(())
}

fn mount(
    repo: &Repo,
    manifest: &Manifest,
    managed: &std::collections::BTreeMap<String, Kind>,
    options: Option<(bool, bool)>,
    force: bool,
    trust_overlay_head: bool,
    force_paths: &BTreeSet<String>,
) -> Result<bool> {
    let dry_run = options.is_some_and(|(dry_run, _)| dry_run);
    let repo = &repo.with_layout(managed.keys());
    let monitors_off = monitors_disabled(repo);
    let bulk = options.is_some() && monitors_off;
    let verified = verify_files(repo, manifest, false, bulk)?;
    let hidden = repo.skipped()?;
    let staged = repo.staged_masked_files(manifest)?;
    let index = repo.index(false)?;
    let needs_journal = options.is_some() && (repo.detached() || manifest.has_masks());
    let prefix = if verified && staged.is_empty() && monitors_off {
        clean_prefix(repo, manifest, managed)?
    } else {
        0
    };
    let mut plans = plan_mount_entries(
        repo,
        manifest,
        managed,
        prefix,
        &hidden,
        &staged,
        MountPlanOptions {
            monitors_off,
            dry_run,
            force,
            trust_overlay_head,
            force_paths,
        },
    )?;
    let ignores: BTreeMap<_, _> = plans
        .iter()
        .filter(|(path, ..)| Path::new(path).ends_with(".gitignore"))
        .map(|(path, value, _)| (path.as_str(), value.as_ref()))
        .collect();
    let changes_ignores = !ignores.is_empty();
    let text = projected_excludes_with_index(
        repo,
        Some(manifest),
        true,
        &ignores,
        Some(&index),
        &BTreeSet::new(),
    )?;
    let exclude_changed = !repo.excludes_match(&text);
    let flags_changed = managed
        .keys()
        .any(|path| index.contains_key(path) && !hidden.contains(path));
    let changed = !plans.is_empty() || exclude_changed || flags_changed || repo.detached();
    plans.sort_by_key(|(path, value, _)| {
        (value.is_some(), !Path::new(path).ends_with(".gitignore"))
    });
    if dry_run || !changed {
        for (path, _, _) in plans {
            crate::say!("would apply {path:?}");
        }
        return Ok(changed);
    }
    let install = || -> Result<()> {
        repo.protect(&text)?;
        repo.skip_many(managed.keys().map(String::as_str), true)?;
        apply_mount_plans(
            repo,
            manifest,
            &plans,
            force,
            trust_overlay_head,
            force_paths,
        )?;
        if changes_ignores || (manifest.has_masks() && !plans.is_empty()) {
            repo.protect(&projected_excludes_with_index(
                repo,
                Some(manifest),
                true,
                &BTreeMap::new(),
                Some(&index),
                &BTreeSet::new(),
            )?)?;
        }
        if repo.detached() {
            fs::remove_file(repo.local("detached.json"))?;
        }
        Ok(())
    };
    if needs_journal || (options.is_some() && changes_ignores) {
        let paths: Vec<_> = managed
            .keys()
            .filter(|path| repo.work(path).is_ok())
            .cloned()
            .collect();
        crate::mutation::run(repo, &paths, install)?;
    } else {
        install()?;
    }
    Ok(changed)
}

pub fn stage_owned(repo: &Repo) -> Result<()> {
    repo.require_mounted()?;
    let manifest = repo.manifest()?;
    validate_overlay(repo, &manifest)?;
    let mut staged = Vec::new();
    for (path, entry) in &manifest.entries {
        if entry.kind == Kind::Delete {
            continue;
        }
        if let Some(value) = repo.work(path)? {
            staged.push((path.as_str(), value));
        } else {
            crate::format::eprintln_labeled(
                "",
                "warning:",
                crate::format::Style::Warning,
                &format!("missing owned file {path:?}; kept staged content, run overgit attach"),
            );
        }
    }
    repo.stage_many(staged.iter().map(|(path, value)| (*path, value)))?;
    repo.save_manifest(&manifest)
}
/// Validate the tree Git will commit. Intent-to-add entries, for example, can
/// appear in ls-files without contributing a blob to the proposed tree.
pub fn validate_commit_tree(repo: &Repo, tree: &str) -> Result<()> {
    let reader = repo.for_inspection();
    let manifest =
        Manifest::parse(&reader.overlay(["cat-file", "blob", &format!("{tree}:{MANIFEST}")])?)?;
    validate_commit_tree_with_manifest(&reader, tree, &manifest)
}

pub(crate) fn validate_commit_tree_with_manifest(
    repo: &Repo,
    tree: &str,
    manifest: &Manifest,
) -> Result<()> {
    let reader = repo.for_inspection();
    let mut expected: BTreeSet<_> = manifest
        .entries
        .iter()
        .filter_map(|(path, entry)| (entry.kind != Kind::Delete).then_some(path.as_str()))
        .collect();
    let listing = reader.overlay(["ls-tree", "-r", "-z", tree])?;
    for row in crate::git::records(&listing) {
        let (header, name) = crate::git::fields(row, "invalid staged tree record")?;
        if name == MANIFEST.as_bytes() {
            ensure!(
                header.starts_with(b"100644 blob "),
                "staged manifest must be a regular file"
            );
            continue;
        }
        let path = str::from_utf8(name)?;
        ensure!(
            expected.remove(path),
            "unexpected staged overlay path {path:?}"
        );
        let (mode, oid) = str::from_utf8(header)?
            .split_once(" blob ")
            .context("expected a staged blob")?;
        crate::model::Snapshot {
            mode: mode.into(),
            data: reader.read_object(path, true, mode, oid)?,
        }
        .validate()?;
    }
    ensure!(
        expected.is_empty(),
        "missing staged overlay payloads: {expected:?}"
    );
    Ok(())
}
type DetachPlan = (String, Option<Snapshot>, Option<Snapshot>, Kind, bool, bool);

fn plan_detach(
    repo: &Repo,
    manifest: &Manifest,
    files: BTreeMap<String, Kind>,
    force: bool,
) -> Result<Vec<DetachPlan>> {
    let mut plans = Vec::new();
    let planner = monitors_disabled(repo).then(|| repo.for_inspection());
    let reader = planner.as_ref().unwrap_or(repo);
    for (path, kind) in files {
        let (work, obstructed) = match reader.work(&path) {
            Ok(work) => (work, false),
            Err(error) => {
                let absolute = reader.safe_path(&path)?;
                let is_obstruction = crate::repo::optional(fs::symlink_metadata(&absolute))?
                    .is_some_and(|m| m.is_dir() || (!m.is_file() && !m.file_type().is_symlink()));
                if is_obstruction {
                    ensure!(
                        force,
                        "directory obstruction at {path:?}; remove it or use --force to overwrite"
                    );
                    (None, true)
                } else {
                    return Err(error);
                }
            }
        };
        let base = reader.indexed(&path, false)?;
        if kind == Kind::Delete
            && let Some(ref current) = work
        {
            let clean = reader.is_clean_work(&path, current, base.as_ref(), false)?;
            ensure!(
                clean || force,
                "uncommitted changes at {path:?}; commit them or use --force to overwrite"
            );
        }
        let mut stage = kind != Kind::Delete && work.is_some();
        if stage
            && (work == base
                || manifest
                    .entries
                    .get(&path)
                    .is_some_and(|entry| work == entry.base))
            && work != reader.indexed(&path, true)?
        {
            stage = false;
            crate::say!("preserved saved overlay for {path:?}; working bytes match the base");
        }
        plans.push((path, base, work, kind, stage, obstructed));
    }
    Ok(plans)
}

pub fn detach(repo: &Repo, force: bool, auto_attach: bool) -> Result<i32> {
    repo.assert_no_sync()?;
    repo.assert_no_pull()?;
    if repo.detached() {
        crate::say!("already detached; use attach to recover an interrupted detach");
        return Ok(0);
    }
    let manifest = repo.manifest()?;
    let files = repo.managed_files(&manifest)?;
    let repo = &repo.with_layout(files.keys());
    validate_overlay(repo, &manifest)?;
    let mut plans = plan_detach(repo, &manifest, files, force)?;
    plans.sort_by_key(|(_, base, ..)| base.is_some());
    let paths: Vec<_> = plans.iter().map(|(path, ..)| path.clone()).collect();
    let journal_paths: Vec<_> = plans
        .iter()
        .filter(|(_, _, _, _, _, obstructed)| !*obstructed)
        .map(|(path, ..)| path.clone())
        .collect();
    let head = repo.overlay_head()?;
    let mut marker = serde_json::json!({"version":1,"complete":false,"started_unix_secs":crate::repo::unix_seconds()?,"overlay_head":head,"paths":paths,"restored":[]});
    crate::mutation::run(repo, &journal_paths, || {
        crate::repo::write_json(&repo.local("detached.json"), &marker)?;
        let to_stage: Vec<_> = plans
            .iter()
            .filter_map(|(path, _, work, _, stage, _)| {
                (*stage)
                    .then(|| work.as_ref().map(|value| (path.as_str(), value)))
                    .flatten()
            })
            .collect();
        repo.stage_many(to_stage)?;
        {
            let target = repo.for_replacement_pass(plans.iter().map(|(path, ..)| path.as_str()));
            for (path, base, work, kind, _, obstructed) in &plans {
                if *obstructed || work != base {
                    let saved = work.as_ref().filter(|_| *kind != Kind::Delete);
                    target.replace_managed(&manifest, path, base.as_ref(), saved, force)?;
                }
            }
        }
        repo.skip_many(paths.iter().map(String::as_str), false)?;
        repo.protect(&exclude_bytes(repo, Some(&manifest), false)?)?;
        marker["restored"] = serde_json::to_value(&paths)?;
        marker["complete"] = true.into();
        marker["auto_attach"] = auto_attach.into();
        crate::repo::write_json(&repo.local("detached.json"), &marker)
    })?;
    let noun = if plans.len() == 1 { "path" } else { "paths" };
    crate::say!(
        "detached {} {noun}; run base Git commands, then overgit attach",
        plans.len()
    );
    Ok(0)
}
