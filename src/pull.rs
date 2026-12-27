use crate::{
    format::{Style, format_path_list, println_labeled},
    git,
    model::{Kind, MANIFEST, Manifest, Snapshot, WorkingFiles},
    mutation::{restore_shared_indexes, shared_indexes},
    ops,
    repo::{Repo, atomic_write, ensure_not_symlink, optional, optional_bytes},
};
use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288f1b904bf";
pub(crate) const PULL_STATE: &str = "pull.json";
pub(crate) const INSTALL_JOURNAL: &str = "pull-install.json";

#[derive(Clone, Copy, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "mirrors the independent CLI flags for overgit pull"
)]
pub struct Options {
    pub cont: bool,
    pub abort: bool,
    pub force: bool,
    pub ff_only: bool,
    pub rebase: bool,
    pub no_rebase: bool,
    pub ff: bool,
    pub no_ff: bool,
    pub quiet: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PullState {
    version: u32,
    started_at_unix: u64,
    operation: String,
    original_head: String,
    branch: Option<String>,
    merge_head: Option<String>,
    current_onto: Option<String>,
    current_commit: Option<String>,
    #[serde(default)]
    rebase_todo: Vec<String>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    materialized: BTreeSet<String>,
    conflicted: Vec<String>,
    merged_tree: String,
    before: BeforeInstall,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BeforeInstall {
    original_head: String,
    #[serde(default)]
    target_head: Option<String>,
    branch: Option<String>,
    manifest: Vec<u8>,
    work: WorkingFiles,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    directories: BTreeMap<String, bool>,
    overlay_index: Vec<u8>,
    #[serde(default)]
    overlay_shared_indexes: BTreeMap<String, Vec<u8>>,
    base_index: Option<Vec<u8>>,
    #[serde(default)]
    base_shared_indexes: BTreeMap<String, Vec<u8>>,
    base_entries: Vec<u8>,
}

type Managed = BTreeMap<String, Kind>;

fn local_safe(repo: &Repo, name: &str) -> Result<PathBuf> {
    let path = repo.local(name);
    ensure_not_symlink(&path)?;
    Ok(path)
}

fn remove_if_exists(path: &Path) -> Result<()> {
    optional(fs::remove_file(path))?;
    Ok(())
}

fn head_matches(repo: &Repo, expected_head: &str, expected_branch: Option<&str>) -> Result<bool> {
    Ok(repo.overlay_head()? == expected_head
        && repo.branch(true, false)?.as_deref() == expected_branch)
}

fn read_state(repo: &Repo) -> Result<Option<PullState>> {
    let Some(bytes) = optional_bytes(&local_safe(repo, PULL_STATE)?)? else {
        return Ok(None);
    };
    let state: PullState =
        serde_json::from_slice(&bytes).context("pull state is corrupt; inspect pull.json")?;
    ensure!(state.version == 2, "unsupported pull state version");
    for path in &state.materialized {
        crate::model::validate_path(path)?;
    }
    state.before.validate(repo)?;
    Ok(Some(state))
}

fn read_install_journal(repo: &Repo) -> Result<Option<BeforeInstall>> {
    let Some(bytes) = optional_bytes(&local_safe(repo, INSTALL_JOURNAL)?)? else {
        return Ok(None);
    };
    let journal: BeforeInstall =
        serde_json::from_slice(&bytes).context("pull install journal is corrupt")?;
    journal.validate(repo)?;
    Ok(Some(journal))
}

pub(crate) fn pending_before_manifest(repo: &Repo) -> Result<Option<Manifest>> {
    if let Some(state) = read_state(repo)? {
        return Ok(Some(Manifest::parse(&state.before.manifest)?));
    }
    read_install_journal(repo)?
        .map(|j| Manifest::parse(&j.manifest))
        .transpose()
}

pub fn state_summary(repo: &Repo) -> Result<Option<serde_json::Value>> {
    let install_interrupted = local_safe(repo, INSTALL_JOURNAL)?.exists();
    if let Some(state) = read_state(repo)? {
        return Ok(Some(serde_json::json!({
            "operation": state.operation,
            "original_head": state.original_head,
            "started_at_unix": state.started_at_unix,
            "conflicted": state.conflicted,
            "install_interrupted": install_interrupted,
        })));
    }
    if let Some(journal) = read_install_journal(repo)? {
        return Ok(Some(serde_json::json!({
            "operation": "install",
            "original_head": journal.original_head,
            "conflicted": [],
            "install_interrupted": true,
        })));
    }
    Ok(None)
}

pub fn run(repo: &Repo, mut opts: Options, raw_args: &[String]) -> Result<i32> {
    repo.assert_attached()?;
    repo.assert_no_sync()?;
    let fetch_args = parse_extra_args(&mut opts, raw_args)?;
    let quiet = opts.quiet || crate::QUIET.load(Ordering::Relaxed);
    if quiet {
        crate::QUIET.store(true, Ordering::Relaxed);
    }

    if opts.cont {
        ensure!(
            fetch_args.is_empty(),
            "pull --continue takes no repository or refspec arguments"
        );
        return continue_pull(repo, opts.force);
    }
    if opts.abort {
        ensure!(
            fetch_args.is_empty(),
            "pull --abort takes no extra arguments"
        );
        return abort_pull(repo);
    }

    repo.assert_no_pull()?;
    let previous = repo.manifest()?;
    ops::validate_overlay(repo, &previous)?;
    let dirty = repo.overlay(["status", "--porcelain", "--untracked-files=no"])?;
    ensure!(
        dirty.is_empty(),
        "overlay has uncommitted changes; commit them before pull"
    );
    check_reference_targets(repo)?;

    let (fetch_args, has_explicit_target) = normalize_arguments(repo, &fetch_args)?;
    fetch_into_overlay(repo, &fetch_args, quiet)?;
    let target = resolve_fetch_target(repo, has_explicit_target)?;

    let head = repo.overlay_head()?;
    let branch = repo.branch(true, false)?;
    let merge_base = if target == head {
        Some(target.clone())
    } else {
        repo.probe(true, &["merge-base", &head, &target])?
    };
    if target == head || merge_base.as_deref() == Some(target.as_str()) {
        crate::say!("Already up to date.");
        return Ok(0);
    }

    let use_rebase = resolve_rebase_mode(repo, opts)?;
    let (ff_only, no_ff) = resolve_ff_mode(repo, opts)?;

    if !use_rebase && !no_ff && merge_base.as_deref() == Some(head.as_str()) {
        let (incoming_bytes, incoming) = read_commit_manifest(repo, &target)?;
        ops::validate_commit_tree_with_manifest(repo, &target, &incoming)?;
        install_commit(
            repo,
            InstallRequest {
                previous: &previous,
                original_head: &head,
                target_head: &target,
                branch: branch.as_deref(),
                manifest_bytes: &incoming_bytes,
                manifest: &incoming,
                existing_before: None,
                force: opts.force,
                materialized: &BTreeSet::new(),
            },
        )?;
        crate::say!("Fast-forward to {}", short_oid(&target));
        return Ok(0);
    }

    ensure!(!ff_only, "Not possible to fast-forward, aborting.");

    if use_rebase {
        run_rebase(repo, &previous, &head, &target, branch, opts.force)
    } else {
        run_merge(repo, &previous, &head, &target, branch, opts.force)
    }
}

fn parse_extra_args(opts: &mut Options, raw_args: &[String]) -> Result<Vec<String>> {
    let mut fetch_args = Vec::new();
    let mut after_sep = false;
    let mut i = 0;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        if after_sep {
            fetch_args.push(arg.clone());
            i += 1;
            continue;
        }
        match arg.as_str() {
            "--" => {
                after_sep = true;
                fetch_args.push(arg.clone());
            }
            "--status" | "--git" => {
                bail!(
                    "unsupported option {arg}; edit conflicted files directly in the working tree and use overgit status, overgit pull --continue, or overgit pull --abort"
                );
            }
            "--continue" => opts.cont = true,
            "--abort" => opts.abort = true,
            "-f" | "--force" => opts.force = true,
            "--ff-only" => opts.ff_only = true,
            "--ff" => opts.ff = true,
            "--no-ff" => opts.no_ff = true,
            "--rebase" | "--rebase=true" => {
                opts.rebase = true;
                opts.no_rebase = false;
            }
            "--no-rebase" | "--rebase=false" => {
                opts.no_rebase = true;
                opts.rebase = false;
            }
            "-q" | "--quiet" => opts.quiet = true,
            _ => fetch_args.push(arg.clone()),
        }
        i += 1;
    }
    ensure!(
        !(opts.cont && opts.abort),
        "cannot combine --continue and --abort"
    );
    ensure!(
        !(opts.rebase && opts.no_rebase),
        "cannot combine --rebase and --no-rebase"
    );
    ensure!(
        !(opts.ff_only && (opts.no_ff || opts.rebase)),
        "cannot combine --ff-only with --no-ff or --rebase"
    );
    ensure!(!(opts.ff && opts.no_ff), "cannot combine --ff and --no-ff");
    Ok(fetch_args)
}

fn normalize_arguments(repo: &Repo, args: &[String]) -> Result<(Vec<String>, bool)> {
    let mut result = args.to_vec();
    let mut index = 0;
    while let Some(argument) = args.get(index) {
        if argument == "--" {
            index += 1;
            break;
        }
        if !argument.starts_with('-') {
            break;
        }
        let takes_value = matches!(
            argument.as_str(),
            "--upload-pack"
                | "--server-option"
                | "--depth"
                | "--shallow-since"
                | "--shallow-exclude"
                | "--deepen"
                | "--filter"
                | "--jobs"
                | "-j"
                | "--refmap"
                | "--negotiation-tip"
                | "--recurse-submodules-default"
        );
        index += if takes_value { 2 } else { 1 };
    }
    let has_explicit_target = index < result.len();
    if let Some(repository) = result.get_mut(index) {
        let remotes = git::text(repo.overlay(["remote"])?)?;
        if !remotes.lines().any(|name| name == repository)
            && !repository.contains(':')
            && !Path::new(repository).is_absolute()
        {
            repo.cwd
                .join(&*repository)
                .to_str()
                .context("non-UTF-8 repository argument")?
                .clone_into(repository);
        }
    }
    Ok((result, has_explicit_target))
}

fn fetch_into_overlay(repo: &Repo, args: &[String], quiet: bool) -> Result<()> {
    let mut cmd = repo.overlay_cmd();
    cmd.args(["-c", "core.hooksPath=/dev/null", "fetch"]);
    if quiet {
        cmd.arg("--quiet");
    }
    cmd.args(args);
    git::checked(&mut cmd, None)?;
    Ok(())
}

fn resolve_fetch_target(repo: &Repo, has_explicit_target: bool) -> Result<String> {
    let fetch_head = repo.git_path(true, "FETCH_HEAD")?;
    let mut targets = Vec::new();
    if let Some(bytes) = optional_bytes(&fetch_head)? {
        let text = String::from_utf8(bytes).context("invalid FETCH_HEAD encoding")?;
        for line in text.lines().filter(|l| !l.is_empty()) {
            let mut fields = line.splitn(3, '\t');
            let oid = fields.next().unwrap_or_default().trim();
            let marker = fields.next().unwrap_or_default();
            if marker.is_empty() && !oid.is_empty() {
                targets.push(oid.to_owned());
            }
        }
    }
    let target = match targets.as_slice() {
        [single] => single.clone(),
        [] => {
            ensure!(
                !has_explicit_target,
                "fetch did not produce a merge target; check the remote and refspec"
            );
            repo.probe(true, &["rev-parse", "--verify", "--quiet", "@{u}"])?
                .context("no upstream tracking branch configured; specify a remote and branch")?
        }
        _ => bail!("octopus merge is not supported; pull a single branch"),
    };
    git::text(repo.overlay(["rev-parse", "--verify", &format!("{target}^{{commit}}")])?)
}

fn resolve_rebase_mode(repo: &Repo, opts: Options) -> Result<bool> {
    if opts.rebase {
        return Ok(true);
    }
    if opts.no_rebase {
        return Ok(false);
    }
    let configured = repo.config_get(true, "pull.rebase")?;
    Ok(matches!(
        configured.as_deref(),
        Some("true" | "1" | "yes" | "on" | "merges")
    ))
}

fn resolve_ff_mode(repo: &Repo, opts: Options) -> Result<(bool, bool)> {
    if opts.ff_only {
        return Ok((true, false));
    }
    if opts.no_ff {
        return Ok((false, true));
    }
    if opts.ff {
        return Ok((false, false));
    }
    let configured = repo.config_get(true, "pull.ff")?;
    Ok(match configured.as_deref() {
        Some("only") => (true, false),
        Some("false" | "0" | "no" | "off") => (false, true),
        _ => (false, false),
    })
}

fn short_oid(oid: &str) -> &str {
    &oid[..7.min(oid.len())]
}

fn check_reference_targets(repo: &Repo) -> Result<()> {
    repo.overlay([
        "fsck",
        "--connectivity-only",
        "--no-reflogs",
        "--no-progress",
        "--no-dangling",
    ])
    .context("pull requires resolvable symbolic references and connected objects")?;
    Ok(())
}

fn read_commit_manifest(repo: &Repo, rev: &str) -> Result<(Vec<u8>, Manifest)> {
    let bytes = repo
        .overlay(["cat-file", "blob", &format!("{rev}:{MANIFEST}")])
        .with_context(|| format!("commit {rev} has no overlay manifest"))?;
    let manifest = Manifest::parse(&bytes)?;
    Ok((bytes, manifest))
}

fn merge_sets(
    base: &BTreeSet<String>,
    ours: &BTreeSet<String>,
    theirs: &BTreeSet<String>,
) -> BTreeSet<String> {
    base.iter()
        .chain(ours)
        .chain(theirs)
        .filter(|item| {
            if ours.contains(*item) == base.contains(*item) {
                theirs.contains(*item)
            } else {
                ours.contains(*item)
            }
        })
        .cloned()
        .collect()
}

fn merge_manifests(base: &Manifest, ours: &Manifest, theirs: &Manifest) -> Option<Manifest> {
    let mut entries = BTreeMap::new();
    let keys: BTreeSet<&str> = base
        .entries
        .keys()
        .chain(ours.entries.keys())
        .chain(theirs.entries.keys())
        .map(String::as_str)
        .collect();
    for key in keys {
        let b = base.entries.get(key);
        let o = ours.entries.get(key);
        let t = theirs.entries.get(key);
        let chosen = if o == t {
            o
        } else if o == b {
            t
        } else if t == b {
            o
        } else {
            return None;
        };
        if let Some(entry) = chosen {
            entries.insert(key.to_owned(), entry.clone());
        }
    }
    let merged = Manifest {
        version: 2,
        entries,
        opaque: merge_sets(&base.opaque, &ours.opaque, &theirs.opaque),
        patterns: merge_sets(&base.patterns, &ours.patterns, &theirs.patterns),
    };
    merged.validate().ok()?;
    Some(merged)
}

struct MergeTreeResult {
    tree: String,
    conflicted: Vec<String>,
    manifest_bytes: Vec<u8>,
    manifest: Manifest,
    allowed_paths: BTreeSet<String>,
}

fn conflict_mark_manifest(
    repo: &Repo,
    base: &Manifest,
    ours: &Manifest,
    theirs: &Manifest,
) -> Result<Vec<u8>> {
    let (base_bytes, ours_bytes, theirs_bytes) = (
        base.to_pretty_bytes()?,
        ours.to_pretty_bytes()?,
        theirs.to_pretty_bytes()?,
    );
    let out = git::merge_file(
        repo.overlay_cmd(),
        ["ours", "base", "theirs"],
        [&ours_bytes, &base_bytes, &theirs_bytes],
        None,
    )?;
    if out.status.code().is_some_and(|code| code >= 0) && git::markers_remain(&out.stdout) {
        return Ok(out.stdout);
    }
    let mut marked = Vec::with_capacity(ours_bytes.len() + theirs_bytes.len() + 48);
    marked.extend_from_slice(b"<<<<<<< ours\n");
    marked.extend_from_slice(&ours_bytes);
    marked.extend_from_slice(b"=======\n");
    marked.extend_from_slice(&theirs_bytes);
    marked.extend_from_slice(b">>>>>>> theirs\n");
    Ok(marked)
}

fn conflict_mark_modify_delete(data: &[u8], ours_kept: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(data.len() + 64);
    if ours_kept {
        buf.extend_from_slice(b"<<<<<<< ours (modified)\n");
        buf.extend_from_slice(data);
        if !buf.ends_with(b"\n") {
            buf.push(b'\n');
        }
        buf.extend_from_slice(b"=======\n>>>>>>> theirs (deleted)\n");
    } else {
        buf.extend_from_slice(b"<<<<<<< ours (deleted)\n=======\n");
        buf.extend_from_slice(data);
        if !buf.ends_with(b"\n") {
            buf.push(b'\n');
        }
        buf.extend_from_slice(b">>>>>>> theirs (modified)\n");
    }
    buf
}

fn update_tree_blobs(repo: &Repo, tree: &str, updates: &[(&str, &str, &[u8])]) -> Result<String> {
    if updates.is_empty() {
        return Ok(tree.to_owned());
    }
    let temp = tempfile::NamedTempFile::new()?;
    fs::remove_file(temp.path())?;
    let temp_repo = repo.with_overlay_index(temp.path());
    temp_repo.overlay(["read-tree", tree])?;
    for (path, mode, data) in updates {
        let blob_oid = git::text(repo.store_blob(data)?)?;
        temp_repo.overlay([
            "update-index",
            "--add",
            "--cacheinfo",
            mode,
            &blob_oid,
            path,
        ])?;
    }
    let new_tree = git::text(temp_repo.overlay(["write-tree"])?)?;
    drop(fs::remove_file(temp.path()));
    Ok(new_tree)
}

fn detect_modify_delete(
    base_manifest: &Manifest,
    ours_manifest: &Manifest,
    theirs_manifest: &Manifest,
    base_blobs: &BTreeMap<String, (String, String)>,
    ours_blobs: &BTreeMap<String, (String, String)>,
    theirs_blobs: &BTreeMap<String, (String, String)>,
    git_conflicted: &BTreeSet<String>,
) -> BTreeMap<String, bool> {
    let mut modify_delete = BTreeMap::new();
    let all_keys: BTreeSet<&str> = base_manifest
        .entries
        .keys()
        .chain(ours_manifest.entries.keys())
        .chain(theirs_manifest.entries.keys())
        .map(String::as_str)
        .collect();
    for path in all_keys {
        let base_kept = base_manifest
            .entries
            .get(path)
            .is_some_and(|e| e.kind != Kind::Delete);
        let ours_kept = ours_manifest
            .entries
            .get(path)
            .is_some_and(|e| e.kind != Kind::Delete);
        let theirs_kept = theirs_manifest
            .entries
            .get(path)
            .is_some_and(|e| e.kind != Kind::Delete);
        let ours_modified = ours_blobs.get(path) != base_blobs.get(path);
        let theirs_modified = theirs_blobs.get(path) != base_blobs.get(path);
        let flagged = git_conflicted.contains(path);
        if (base_kept && ours_kept && ours_modified && !theirs_kept)
            || (base_kept && theirs_kept && theirs_modified && !ours_kept)
            || (flagged && ours_kept != theirs_kept)
        {
            modify_delete.insert(path.to_owned(), ours_kept);
        }
    }
    modify_delete
}

fn run_git_merge_tree(
    repo: &Repo,
    merge_base: Option<&str>,
    ours: &str,
    theirs: &str,
) -> Result<(String, BTreeSet<String>)> {
    let mut cmd = repo.overlay_cmd();
    cmd.args([
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        "-z",
    ]);
    if let Some(base) = merge_base {
        cmd.arg(format!("--merge-base={base}"));
    }
    cmd.args([ours, theirs]);
    let out = git::output(&mut cmd, None)?;
    let code = out.status.code().unwrap_or(2);
    ensure!(
        code == 0 || code == 1,
        "Git merge-tree failed\n{}",
        String::from_utf8_lossy(&out.stderr).trim_end()
    );
    let mut parts = out.stdout.split(|&b| b == 0);
    let tree = str::from_utf8(parts.next().context("missing merge-tree oid")?)?.to_owned();
    let mut conflicted = BTreeSet::new();
    if code == 1 {
        for raw in parts {
            if raw.is_empty() {
                break;
            }
            let path = str::from_utf8(raw).context("non-UTF-8 conflicted overlay path")?;
            conflicted.insert(path.to_owned());
        }
    }
    Ok((tree, conflicted))
}

fn merge_tree_3way(
    repo: &Repo,
    merge_base: Option<&str>,
    ours: &str,
    theirs: &str,
) -> Result<MergeTreeResult> {
    let (mut tree, mut conflicted) = run_git_merge_tree(repo, merge_base, ours, theirs)?;

    let base_rev = if let Some(base) = merge_base {
        Some(base.to_owned())
    } else {
        repo.probe(true, &["merge-base", ours, theirs])?
    };
    let (ours_bytes, ours_manifest) = read_commit_manifest(repo, ours)?;
    let (_, theirs_manifest) = read_commit_manifest(repo, theirs)?;
    let base_manifest = match base_rev.as_deref() {
        Some(rev) if rev != EMPTY_TREE => read_commit_manifest(repo, rev)
            .map(|(_, m)| m)
            .unwrap_or_default(),
        _ => Manifest::default(),
    };
    let ours_blobs = list_tree_blobs(repo, ours)?;
    let theirs_blobs = list_tree_blobs(repo, theirs)?;
    let base_blobs = match base_rev.as_deref() {
        Some(rev) if rev != EMPTY_TREE => list_tree_blobs(repo, rev).unwrap_or_default(),
        _ => BTreeMap::new(),
    };
    let modify_delete = detect_modify_delete(
        &base_manifest,
        &ours_manifest,
        &theirs_manifest,
        &base_blobs,
        &ours_blobs,
        &theirs_blobs,
        &conflicted,
    );

    let mut tree_updates: Vec<(String, String, Vec<u8>)> = Vec::new();
    let (manifest_bytes, manifest) = if ours_manifest == theirs_manifest && modify_delete.is_empty()
    {
        if conflicted.remove(MANIFEST) {
            tree_updates.push((MANIFEST.to_owned(), "100644".to_owned(), ours_bytes.clone()));
        }
        (ours_bytes, ours_manifest.clone())
    } else if modify_delete.is_empty()
        && let Some(merged) = merge_manifests(&base_manifest, &ours_manifest, &theirs_manifest)
    {
        let bytes = merged.to_pretty_bytes()?;
        tree_updates.push((MANIFEST.to_owned(), "100644".to_owned(), bytes.clone()));
        conflicted.remove(MANIFEST);
        (bytes, merged)
    } else {
        conflicted.insert(MANIFEST.to_owned());
        let marked =
            conflict_mark_manifest(repo, &base_manifest, &ours_manifest, &theirs_manifest)?;
        (marked, ours_manifest.clone())
    };

    for (path, ours_kept) in &modify_delete {
        conflicted.insert(path.clone());
        let side_blob = if *ours_kept {
            ours_blobs.get(path)
        } else {
            theirs_blobs.get(path)
        };
        if let Some((mode, oid)) = side_blob {
            let snap = repo.blob(path, true, mode.clone(), oid)?;
            if snap.mode != "120000" && !snap.data.contains(&0) {
                let marked = conflict_mark_modify_delete(&snap.data, *ours_kept);
                tree_updates.push((path.clone(), snap.mode, marked));
            } else {
                tree_updates.push((path.clone(), snap.mode, snap.data));
            }
        }
    }

    if !tree_updates.is_empty() {
        let refs: Vec<(&str, &str, &[u8])> = tree_updates
            .iter()
            .map(|(p, m, d)| (p.as_str(), m.as_str(), d.as_slice()))
            .collect();
        tree = update_tree_blobs(repo, &tree, &refs)?;
    }

    let allowed_paths: BTreeSet<String> = ours_manifest
        .entries
        .keys()
        .chain(theirs_manifest.entries.keys())
        .chain(manifest.entries.keys())
        .cloned()
        .collect();

    Ok(MergeTreeResult {
        tree,
        conflicted: conflicted.into_iter().collect(),
        manifest_bytes,
        manifest,
        allowed_paths,
    })
}

fn commit_tree_merge(
    repo: &Repo,
    tree: &str,
    head: &str,
    target: &str,
    branch: Option<&str>,
) -> Result<String> {
    let target_label = short_oid(target);
    let message = match branch.and_then(|b| b.strip_prefix("refs/heads/")) {
        Some(name) => format!("Merge commit '{target_label}' into {name}"),
        None => format!("Merge commit '{target_label}'"),
    };
    git::text(git::checked(
        repo.overlay_cmd().args([
            "commit-tree",
            tree,
            "-p",
            head,
            "-p",
            target,
            "-m",
            &message,
        ]),
        None,
    )?)
}

fn commit_tree_replay(repo: &Repo, tree: &str, parent: &str, original: &str) -> Result<String> {
    let meta = git::text(repo.overlay([
        "show",
        "-s",
        "--format=%an%x00%ae%x00%ad%x00%B",
        "--date=raw",
        original,
    ])?)?;
    let mut fields = meta.splitn(4, '\0');
    let author_name = fields.next().context("missing author name")?;
    let author_email = fields.next().context("missing author email")?;
    let author_date = fields.next().context("missing author date")?;
    let message = fields.next().context("missing commit message")?;
    let mut cmd = repo.overlay_cmd();
    cmd.env("GIT_AUTHOR_NAME", author_name)
        .env("GIT_AUTHOR_EMAIL", author_email)
        .env("GIT_AUTHOR_DATE", author_date)
        .args(["commit-tree", tree, "-p", parent]);
    git::text(git::checked(&mut cmd, Some(message.as_bytes()))?)
}

fn run_merge(
    repo: &Repo,
    previous: &Manifest,
    head: &str,
    target: &str,
    branch: Option<String>,
    force: bool,
) -> Result<i32> {
    let result = merge_tree_3way(repo, None, head, target)?;
    if result.conflicted.is_empty() {
        ops::validate_commit_tree(repo, &result.tree)?;
        let commit = commit_tree_merge(repo, &result.tree, head, target, branch.as_deref())?;
        install_commit(
            repo,
            InstallRequest {
                previous,
                original_head: head,
                target_head: &commit,
                branch: branch.as_deref(),
                manifest_bytes: &result.manifest_bytes,
                manifest: &result.manifest,
                existing_before: None,
                force,
                materialized: &BTreeSet::new(),
            },
        )?;
        crate::say!("Merged {}", short_oid(target));
        return Ok(0);
    }
    let (before, materialized) =
        capture_conflict_before(repo, previous, &result, head, branch.clone(), force)?;
    enter_conflict(
        repo,
        previous,
        &result,
        &PullState {
            version: 2,
            started_at_unix: crate::repo::unix_seconds()?,
            operation: "merge".into(),
            original_head: head.to_owned(),
            branch,
            merge_head: Some(target.to_owned()),
            current_onto: None,
            current_commit: None,
            rebase_todo: Vec::new(),
            force,
            materialized,
            conflicted: result.conflicted.clone(),
            merged_tree: result.tree.clone(),
            before,
        },
        force,
        &BTreeSet::new(),
    )
}

fn enter_conflict(
    repo: &Repo,
    previous: &Manifest,
    result: &MergeTreeResult,
    state: &PullState,
    force: bool,
    previous_materialized: &BTreeSet<String>,
) -> Result<i32> {
    materialize_conflict(repo, previous, result, state, force, previous_materialized)?;
    report_conflict(&state.operation, &state.conflicted);
    Ok(3)
}

enum ReplayOutcome {
    Done(String),
    Conflict {
        onto: String,
        current_commit: String,
        remaining: Vec<String>,
        result: Box<MergeTreeResult>,
    },
}

fn replay_commits(repo: &Repo, mut onto: String, commits: &[String]) -> Result<ReplayOutcome> {
    for (idx, commit) in commits.iter().enumerate() {
        let parent = repo
            .probe(
                true,
                &["rev-parse", "--verify", "--quiet", &format!("{commit}^")],
            )?
            .unwrap_or_else(|| EMPTY_TREE.to_owned());
        let result = merge_tree_3way(repo, Some(&parent), &onto, commit)?;
        if !result.conflicted.is_empty() {
            return Ok(ReplayOutcome::Conflict {
                onto,
                current_commit: commit.clone(),
                remaining: commits[idx + 1..].to_vec(),
                result: Box::new(result),
            });
        }
        let onto_tree = git::text(repo.overlay(["rev-parse", &format!("{onto}^{{tree}}")])?)?;
        if result.tree == onto_tree {
            continue;
        }
        ops::validate_commit_tree(repo, &result.tree)?;
        onto = commit_tree_replay(repo, &result.tree, &onto, commit)?;
    }
    Ok(ReplayOutcome::Done(onto))
}

fn run_rebase(
    repo: &Repo,
    previous: &Manifest,
    head: &str,
    target: &str,
    branch: Option<String>,
    force: bool,
) -> Result<i32> {
    let raw = git::text(repo.overlay([
        "rev-list",
        "--reverse",
        "--topo-order",
        "--no-merges",
        &format!("{target}..{head}"),
    ])?)?;
    let commits: Vec<String> = raw
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    match replay_commits(repo, target.to_owned(), &commits)? {
        ReplayOutcome::Done(final_commit) => {
            let (incoming_bytes, incoming) = read_commit_manifest(repo, &final_commit)?;
            ops::validate_commit_tree_with_manifest(repo, &final_commit, &incoming)?;
            install_commit(
                repo,
                InstallRequest {
                    previous,
                    original_head: head,
                    target_head: &final_commit,
                    branch: branch.as_deref(),
                    manifest_bytes: &incoming_bytes,
                    manifest: &incoming,
                    existing_before: None,
                    force,
                    materialized: &BTreeSet::new(),
                },
            )?;
            crate::say!("Rebased onto {}", short_oid(target));
            Ok(0)
        }
        ReplayOutcome::Conflict {
            onto,
            current_commit,
            remaining,
            result,
        } => {
            let (before, materialized) =
                capture_conflict_before(repo, previous, &result, head, branch.clone(), force)?;
            enter_conflict(
                repo,
                previous,
                &result,
                &PullState {
                    version: 2,
                    started_at_unix: crate::repo::unix_seconds()?,
                    operation: "rebase".into(),
                    original_head: head.to_owned(),
                    branch,
                    merge_head: None,
                    current_onto: Some(onto),
                    current_commit: Some(current_commit),
                    rebase_todo: remaining,
                    force,
                    materialized,
                    conflicted: result.conflicted.clone(),
                    merged_tree: result.tree.clone(),
                    before,
                },
                force,
                &BTreeSet::new(),
            )
        }
    }
}

fn list_tree_blobs(repo: &Repo, tree: &str) -> Result<BTreeMap<String, (String, String)>> {
    let bytes = repo.overlay(["ls-tree", "-r", "-z", tree])?;
    let mut blobs = BTreeMap::new();
    for row in git::records(&bytes) {
        let (header, name) = git::fields(row, "invalid tree record")?;
        if name == MANIFEST.as_bytes() {
            continue;
        }
        let path = str::from_utf8(name)?.to_owned();
        let (mode, oid) = str::from_utf8(header)?
            .split_once(" blob ")
            .context("expected blob in merge tree")?;
        blobs.insert(path, (mode.to_owned(), oid.to_owned()));
    }
    Ok(blobs)
}

fn list_tree_blobs_allowed(
    repo: &Repo,
    tree: &str,
    allowed_paths: &BTreeSet<String>,
) -> Result<BTreeMap<String, (String, String)>> {
    let mut blobs = list_tree_blobs(repo, tree)?;
    blobs.retain(|path, _| allowed_paths.contains(path));
    Ok(blobs)
}

fn capture_work_path(repo: &Repo, path: &str, force: bool) -> Result<Option<Snapshot>> {
    repo.work_or_obstruction(path, force).map(|(work, _)| work)
}

fn preflight_conflict_paths(
    repo: &Repo,
    previous: &Manifest,
    result: &MergeTreeResult,
    force: bool,
    already_materialized: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let (old_files, incoming) = preflight(
        repo,
        previous,
        &result.manifest,
        force,
        already_materialized,
    )?;
    let tree_blobs = list_tree_blobs_allowed(repo, &result.tree, &result.allowed_paths)?;
    let paths: BTreeSet<String> = old_files
        .keys()
        .chain(incoming.keys())
        .chain(tree_blobs.keys())
        .cloned()
        .collect();
    let repo_layout = repo.with_layout(&paths);
    for path in tree_blobs.keys() {
        repo_layout.validate_leaf(path)?;
        if !old_files.contains_key(path) {
            if already_materialized.contains(path) {
                repo_layout.assert_base_unstaged(path)?;
            } else {
                repo_layout.staged_base_safe(path)?;
            }
        }
        check_dirty_path(
            &repo_layout,
            path,
            force || already_materialized.contains(path),
        )?;
    }
    Ok(paths)
}

fn capture_conflict_before(
    repo: &Repo,
    previous: &Manifest,
    result: &MergeTreeResult,
    head: &str,
    branch: Option<String>,
    force: bool,
) -> Result<(BeforeInstall, BTreeSet<String>)> {
    let paths = preflight_conflict_paths(repo, previous, result, force, &BTreeSet::new())?;
    let repo_layout = repo.with_layout(&paths);
    let before = BeforeInstall::capture(
        &repo_layout,
        paths.clone(),
        head.to_owned(),
        None,
        branch,
        force,
    )?;
    Ok((before, paths))
}

fn release_paths<'a>(
    repo: &Repo,
    previous: &Manifest,
    candidates: impl IntoIterator<Item = &'a String>,
    keep: impl Fn(&str) -> bool,
    force: bool,
    materialized: &BTreeSet<String>,
) -> Result<()> {
    let mut released = Vec::new();
    for path in candidates
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|path| !keep(path))
    {
        released.push((path, repo.indexed(path, false)?));
    }
    released.sort_by_key(|(_, base)| base.is_some());
    for (path, base) in released {
        let allow_overwrite = force || materialized.contains(path);
        repo.replace_managed(previous, path, base.as_ref(), None, allow_overwrite)?;
        repo.skip(path, false)?;
    }
    Ok(())
}

fn materialize_conflict(
    repo: &Repo,
    previous: &Manifest,
    result: &MergeTreeResult,
    state: &PullState,
    force: bool,
    previous_materialized: &BTreeSet<String>,
) -> Result<()> {
    let tree_blobs = list_tree_blobs_allowed(repo, &result.tree, &result.allowed_paths)?;
    let old_files = repo.managed_files(previous)?;
    let effective_files = repo.managed_files(&result.manifest)?;
    let all_paths: BTreeSet<String> = old_files
        .keys()
        .chain(effective_files.keys())
        .chain(tree_blobs.keys())
        .chain(state.materialized.iter())
        .cloned()
        .collect();
    let repo = &repo.with_layout(&all_paths);

    // Exclude every untracked materialized or owned path (including paths inside
    // opaque directories or matching delete patterns) so base `git status` stays clean.
    let mut extra_untracked: BTreeSet<String> = tree_blobs.keys().cloned().collect();
    for (path, kind) in &effective_files {
        if *kind != Kind::Delete {
            extra_untracked.insert(path.clone());
        }
    }
    let exclude =
        ops::exclude_bytes_with_extra(repo, Some(&result.manifest), true, &extra_untracked)?;

    crate::repo::write_json(&local_safe(repo, PULL_STATE)?, state)?;

    let apply = || -> Result<()> {
        repo.protect(&exclude)?;
        repo.skip_many(all_paths.iter().map(String::as_str), true)?;
        let mut to_write = Vec::new();
        for (path, (mode, oid)) in &tree_blobs {
            to_write.push((path.as_str(), repo.blob(path, true, mode.clone(), oid)?));
        }
        for (path, kind) in &effective_files {
            if *kind == Kind::Delete && !tree_blobs.contains_key(path) {
                let allow_overwrite = force || previous_materialized.contains(path);
                repo.replace_managed(&result.manifest, path, None, None, allow_overwrite)?;
            }
        }
        release_paths(
            repo,
            previous,
            old_files.keys().chain(state.materialized.iter()),
            |path| effective_files.contains_key(path) || tree_blobs.contains_key(path),
            force,
            previous_materialized,
        )?;
        for (path, snapshot) in &to_write {
            let allow_overwrite = force || previous_materialized.contains(*path);
            repo.replace_managed(
                &result.manifest,
                path,
                Some(snapshot),
                None,
                allow_overwrite,
            )?;
        }
        atomic_write(&repo.root.join(MANIFEST), &result.manifest_bytes)?;
        Ok(())
    };
    if let Err(error) = apply() {
        let restored = crate::mutation::GitIndexLock::acquire(&repo.index_path(true)?)
            .and_then(|_guard| {
                let _refs = repo.hold_overlay_head()?;
                state.before.clone().restore(repo)
            })
            .and_then(|()| remove_if_exists(&local_safe(repo, PULL_STATE)?));
        if let Err(rollback) = restored {
            return Err(error.context(format!(
                "pull conflict materialization failed and rollback failed ({rollback:#}); run overgit pull --abort"
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn report_conflict(operation: &str, conflicted: &[String]) {
    if crate::QUIET.load(Ordering::Relaxed) {
        return;
    }
    let count = conflicted.len();
    let noun = if count == 1 { "path" } else { "paths" };
    println_labeled(
        "",
        "conflict:",
        Style::Warning,
        &format!(
            "pull {operation} has {count} conflicted {noun}: {}",
            format_path_list(conflicted)
        ),
    );
    println_labeled(
        "  ",
        "hint:",
        Style::Hint,
        "edit conflicted files, then run overgit pull --continue (or overgit pull --abort)",
    );
}

fn stage_working_tree(repo: &Repo, manifest: &Manifest) -> Result<(Vec<u8>, String)> {
    let manifest_bytes = fs::read(repo.root.join(MANIFEST))?;
    let parsed = Manifest::parse(&manifest_bytes)?;
    ensure!(
        parsed == *manifest,
        "manifest changed unexpectedly during staging"
    );
    let temp = tempfile::NamedTempFile::new()?;
    fs::remove_file(temp.path())?;
    let temp_repo = repo.with_overlay_index(temp.path());
    let mut entries = vec![(
        MANIFEST.to_owned(),
        Snapshot::regular(manifest_bytes.clone()),
    )];
    for (path, entry) in &manifest.entries {
        if entry.kind == Kind::Delete {
            continue;
        }
        let work = repo
            .work(path)?
            .with_context(|| format!("missing owned file {path:?}"))?;
        entries.push((path.clone(), work));
    }
    temp_repo.stage_many(entries.iter().map(|(p, s)| (p.as_str(), s)))?;
    let tree = git::text(temp_repo.overlay(["write-tree"])?)?;
    drop(fs::remove_file(temp.path()));
    ops::validate_commit_tree(repo, &tree)?;
    Ok((manifest_bytes, tree))
}

fn remaining_conflict_markers(repo: &Repo, state: &PullState, force: bool) -> Result<Vec<String>> {
    if force {
        return Ok(Vec::new());
    }
    let manifest_path = repo.root.join(MANIFEST);
    ensure_not_symlink(&manifest_path)?;
    let raw_manifest = fs::read(&manifest_path)?;
    let parsed_manifest = Manifest::parse(&raw_manifest).ok();
    let fallback_manifest = Manifest::parse(&state.before.manifest)?;
    let layout_manifest = parsed_manifest.as_ref().unwrap_or(&fallback_manifest);
    let managed = repo.managed_files(layout_manifest)?;
    let layout_paths: BTreeSet<String> = managed
        .keys()
        .chain(state.materialized.iter())
        .chain(state.conflicted.iter().filter(|p| p.as_str() != MANIFEST))
        .cloned()
        .collect();
    let repo_layout = repo.with_layout(&layout_paths);

    let mut still_conflicted = Vec::new();
    for path in &state.conflicted {
        if path == MANIFEST {
            if git::markers_remain(&raw_manifest) {
                still_conflicted.push(path.clone());
            }
            continue;
        }
        if let Some(work) = repo_layout.work(path)?
            && git::markers_remain(&work.data)
        {
            still_conflicted.push(path.clone());
        }
    }
    Ok(still_conflicted)
}

fn prepare_rebase_step_conflict(
    repo: &Repo,
    manifest: &Manifest,
    result: &MergeTreeResult,
    state: &mut PullState,
    effective_force: bool,
) -> Result<BTreeSet<String>> {
    let step_paths =
        preflight_conflict_paths(repo, manifest, result, effective_force, &state.materialized)?;
    let repo_layout = repo.with_layout(&step_paths);
    state
        .before
        .extend_paths(&repo_layout, &step_paths, effective_force)?;
    let previous_materialized = state.materialized.clone();
    state.materialized.extend(step_paths);
    Ok(previous_materialized)
}

fn continue_rebase(
    repo: &Repo,
    mut state: PullState,
    previous: &Manifest,
    manifest: &Manifest,
    resolved_tree: &str,
    effective_force: bool,
) -> Result<i32> {
    let onto = state
        .current_onto
        .as_deref()
        .context("pending rebase pull is missing current_onto")?;
    let current_commit = state
        .current_commit
        .as_deref()
        .context("pending rebase pull is missing current_commit")?;
    let onto_tree = git::text(repo.overlay(["rev-parse", &format!("{onto}^{{tree}}")])?)?;
    let next_onto = if resolved_tree == onto_tree {
        onto.to_owned()
    } else {
        commit_tree_replay(repo, resolved_tree, onto, current_commit)?
    };
    match replay_commits(repo, next_onto, &state.rebase_todo)? {
        ReplayOutcome::Done(final_commit) => {
            let (final_bytes, final_manifest) = read_commit_manifest(repo, &final_commit)?;
            ops::validate_commit_tree_with_manifest(repo, &final_commit, &final_manifest)?;
            install_commit(
                repo,
                InstallRequest {
                    previous,
                    original_head: &state.original_head,
                    target_head: &final_commit,
                    branch: state.branch.as_deref(),
                    manifest_bytes: &final_bytes,
                    manifest: &final_manifest,
                    existing_before: Some(state.before),
                    force: effective_force,
                    materialized: &state.materialized,
                },
            )?;
            fs::remove_file(local_safe(repo, PULL_STATE)?)?;
            crate::say!("pull complete");
            Ok(0)
        }
        ReplayOutcome::Conflict {
            onto,
            current_commit,
            remaining,
            result,
        } => {
            let previous_materialized =
                prepare_rebase_step_conflict(repo, manifest, &result, &mut state, effective_force)?;
            enter_conflict(
                repo,
                manifest,
                &result,
                &PullState {
                    version: 2,
                    started_at_unix: state.started_at_unix,
                    operation: "rebase".into(),
                    original_head: state.original_head,
                    branch: state.branch,
                    merge_head: None,
                    current_onto: Some(onto),
                    current_commit: Some(current_commit),
                    rebase_todo: remaining,
                    force: effective_force,
                    materialized: state.materialized,
                    conflicted: result.conflicted.clone(),
                    merged_tree: result.tree.clone(),
                    before: state.before,
                },
                effective_force,
                &previous_materialized,
            )
        }
    }
}

fn continue_pull(repo: &Repo, force: bool) -> Result<i32> {
    match recover_install(repo)? {
        InstallRecovery::AlreadyInstalled => {
            crate::say!("pull was already installed before interruption");
            return Ok(0);
        }
        InstallRecovery::RolledBack => {
            bail!(
                "interrupted pull installation was rolled back to pre-pull state; run overgit pull again"
            );
        }
        InstallRecovery::None => {}
    }
    let state = read_state(repo)?.context("no pull is in progress")?;
    ensure!(
        head_matches(repo, &state.original_head, state.branch.as_deref())?,
        "overlay HEAD or branch changed while pull was pending; restore it or run overgit pull --abort"
    );

    let still_conflicted = remaining_conflict_markers(repo, &state, force)?;
    if !still_conflicted.is_empty() {
        if !crate::QUIET.load(Ordering::Relaxed) {
            println_labeled(
                "",
                "conflict:",
                Style::Warning,
                &format!(
                    "conflict markers remain in: {}",
                    format_path_list(&still_conflicted)
                ),
            );
            println_labeled(
                "  ",
                "hint:",
                Style::Hint,
                "edit conflicted files and run overgit pull --continue (or pass --force)",
            );
        }
        return Ok(3);
    }

    let manifest = repo.manifest()?;
    let managed = repo.managed_files(&manifest)?;
    let repo_layout = repo.with_layout(managed.keys());
    for path in &state.conflicted {
        if path != MANIFEST
            && manifest
                .entries
                .get(path)
                .is_some_and(|e| e.kind != Kind::Delete)
        {
            ensure!(
                repo_layout.work(path)?.is_some(),
                "resolved file {path:?} is missing"
            );
        }
    }

    let (manifest_bytes, resolved_tree) = stage_working_tree(&repo_layout, &manifest)?;
    let previous = Manifest::parse(&state.before.manifest)?;
    let effective_force = state.force || force;

    if state.operation == "merge" {
        let target = state
            .merge_head
            .as_deref()
            .context("pending merge pull is missing merge_head")?;
        let final_commit = commit_tree_merge(
            repo,
            &resolved_tree,
            &state.original_head,
            target,
            state.branch.as_deref(),
        )?;
        install_commit(
            repo,
            InstallRequest {
                previous: &previous,
                original_head: &state.original_head,
                target_head: &final_commit,
                branch: state.branch.as_deref(),
                manifest_bytes: &manifest_bytes,
                manifest: &manifest,
                existing_before: Some(state.before),
                force: effective_force,
                materialized: &state.materialized,
            },
        )?;
        fs::remove_file(local_safe(repo, PULL_STATE)?)?;
        crate::say!("pull complete");
        return Ok(0);
    }

    continue_rebase(
        repo,
        state,
        &previous,
        &manifest,
        &resolved_tree,
        effective_force,
    )
}

fn abort_pull(repo: &Repo) -> Result<i32> {
    match recover_install(repo)? {
        InstallRecovery::AlreadyInstalled => {
            crate::say!(
                "pull was already installed before interruption; keeping the installed result"
            );
            return Ok(0);
        }
        InstallRecovery::RolledBack => {
            crate::say!("aborted pull");
            return Ok(0);
        }
        InstallRecovery::None => {}
    }
    let state = read_state(repo)?.context("no pull is in progress")?;
    ensure!(
        head_matches(repo, &state.original_head, state.branch.as_deref())?,
        "overlay HEAD or branch changed while pull was pending; restore it before aborting"
    );
    let _guard = crate::mutation::GitIndexLock::acquire(&repo.index_path(true)?)?;
    let _refs = repo.hold_overlay_head()?;
    state.before.restore(repo)?;
    fs::remove_file(local_safe(repo, PULL_STATE)?)?;
    crate::say!("aborted pull");
    Ok(0)
}

fn check_dirty_path(repo: &Repo, path: &str, force: bool) -> Result<()> {
    let (work, _) = repo.work_or_obstruction(path, force)?;
    if let Some(current) = work
        && !force
        && !repo.is_clean_work(path, &current, None, true)?
    {
        bail!("uncommitted changes at {path:?}; commit them or use --force to overwrite");
    }
    Ok(())
}

fn preflight(
    repo: &Repo,
    previous: &Manifest,
    incoming: &Manifest,
    force: bool,
    materialized: &BTreeSet<String>,
) -> Result<(Managed, Managed)> {
    let old_files = repo.managed_files(previous)?;
    let files = repo.managed_files(incoming)?;
    let layout = repo.with_layout(old_files.keys().chain(files.keys()));
    let repo = &layout;
    for dir in incoming.opaque.difference(&previous.opaque) {
        repo.assert_base_unstaged(dir)?;
    }
    repo.assert_patterns_unstaged(
        incoming,
        incoming
            .patterns
            .difference(&previous.patterns)
            .map(String::as_str),
    )?;
    for (path, kind) in &files {
        if !old_files.contains_key(path) {
            if materialized.contains(path) {
                repo.assert_base_unstaged(path)?;
            } else {
                repo.staged_base_safe(path)?;
            }
        }
        check_dirty_path(repo, path, force || materialized.contains(path))?;
        if *kind == Kind::Add || (*kind == Kind::Replace && repo.index_file(path, false)?.is_none())
        {
            ensure!(
                !path.contains('\n') && !path.ends_with('\r'),
                "added path cannot be represented in Git exclude at {path:?}"
            );
        }
    }
    for path in old_files.keys() {
        if !files.contains_key(path) {
            check_dirty_path(repo, path, force || materialized.contains(path))?;
        }
    }
    Ok((old_files, files))
}

struct InstallRequest<'a> {
    previous: &'a Manifest,
    original_head: &'a str,
    target_head: &'a str,
    branch: Option<&'a str>,
    manifest_bytes: &'a [u8],
    manifest: &'a Manifest,
    existing_before: Option<BeforeInstall>,
    force: bool,
    materialized: &'a BTreeSet<String>,
}

fn publish_commit(
    current: &Repo,
    req: &InstallRequest<'_>,
    previous_now: &Managed,
    incoming_now: &Managed,
    index: &Path,
    target: tempfile::NamedTempFile,
    refs: git::RefTransaction,
) -> Result<()> {
    target.persist(index)?;
    let paths = previous_now
        .keys()
        .chain(incoming_now.keys())
        .chain(req.materialized.iter());
    let repo = &current.with_layout(paths);
    release_paths(
        repo,
        req.previous,
        previous_now.keys().chain(req.materialized.iter()),
        |path| incoming_now.contains_key(path),
        req.force,
        req.materialized,
    )?;
    atomic_write(&repo.root.join(MANIFEST), req.manifest_bytes)?;
    ops::reconcile_pull(
        repo,
        req.manifest,
        incoming_now,
        req.force,
        req.materialized,
    )?;
    refs.commit()
}

fn rollback_failed_install(
    repo: &Repo,
    recovery: BeforeInstall,
    recovery_path: &Path,
    original_head: &str,
    branch: Option<&str>,
    error: anyhow::Error,
) -> Result<()> {
    let _refs = repo.hold_overlay_head()?;
    ensure!(
        head_matches(repo, original_head, branch)?,
        "{error:#}; overlay HEAD changed, preserve pull-install.json for manual recovery"
    );
    match recovery.restore(repo).and_then(|()| {
        remove_if_exists(&local_safe(repo, PULL_STATE)?)?;
        remove_if_exists(recovery_path)
    }) {
        Ok(()) => {
            Err(error.context("pull could not be installed; original overlay state was restored"))
        }
        Err(rollback) => Err(error.context(format!(
            "pull could not be installed; rollback also failed ({rollback:#}); previous content remains in overlay commit {original_head}"
        ))),
    }
}

struct PreparedInstall {
    target: tempfile::NamedTempFile,
    _guard: crate::mutation::GitIndexLock,
    refs: git::RefTransaction,
    current: Repo,
    previous_now: Managed,
    incoming_now: Managed,
}

fn prepare_install(
    repo: &Repo,
    req: &InstallRequest<'_>,
    old_files: &Managed,
    incoming: &Managed,
    index: &Path,
    recovery: &mut BeforeInstall,
    recovery_path: &Path,
) -> Result<PreparedInstall> {
    let expected_index = recovery.overlay_index.clone();
    let expected_manifest = recovery.manifest.clone();
    let target = tempfile::NamedTempFile::new_in(index.parent().context("index has no parent")?)?;
    repo.overlay([
        "read-tree",
        &format!("--index-output={}", target.path().display()),
        req.target_head,
    ])?;
    let current = Repo::discover(&repo.root)?;
    let (previous_now, incoming_now) = preflight(
        &current,
        req.previous,
        req.manifest,
        req.force,
        req.materialized,
    )?;
    let current_paths: BTreeSet<_> = previous_now
        .keys()
        .chain(incoming_now.keys())
        .chain(req.materialized.iter())
        .cloned()
        .collect();
    let has_pull_state = local_safe(repo, PULL_STATE)?.exists();
    if (previous_now != *old_files
        || incoming_now != *incoming
        || current.base(["ls-files", "--stage", "-z"])? != recovery.base_entries)
        && !has_pull_state
    {
        let layout = current.with_layout(&current_paths);
        recovery.snapshot_base(&layout, current_paths, req.force)?;
        crate::repo::write_json(recovery_path, recovery)?;
    }
    let guard = crate::mutation::GitIndexLock::acquire(index)?;
    let mut ref_cmd = repo.overlay_cmd();
    ref_cmd.args(["-c", "core.hooksPath=/dev/null"]);
    let refs = git::RefTransaction::prepare(
        ref_cmd,
        &format!("update HEAD {} {}\n", req.target_head, req.original_head),
    )?;
    ensure!(
        head_matches(repo, req.original_head, req.branch)?,
        "overlay HEAD changed during pull installation"
    );
    if !has_pull_state {
        ensure!(
            fs::read(index)? == expected_index
                && fs::read(repo.root.join(MANIFEST))? == expected_manifest,
            "original overlay changed during pull installation"
        );
    }
    Ok(PreparedInstall {
        target,
        _guard: guard,
        refs,
        current,
        previous_now,
        incoming_now,
    })
}

fn install_commit(repo: &Repo, mut req: InstallRequest<'_>) -> Result<()> {
    let (old_files, incoming) = preflight(
        repo,
        req.previous,
        req.manifest,
        req.force,
        req.materialized,
    )?;
    let paths: BTreeSet<_> = old_files
        .keys()
        .chain(incoming.keys())
        .chain(req.materialized.iter())
        .cloned()
        .collect();
    let repo = &repo.with_layout(&paths);
    let mut recovery = if let Some(mut before) = req.existing_before.take() {
        before.target_head = Some(req.target_head.to_owned());
        before.extend_paths(repo, &paths, req.force)?;
        before
    } else {
        BeforeInstall::capture(
            repo,
            paths.clone(),
            req.original_head.to_owned(),
            Some(req.target_head.to_owned()),
            req.branch.map(str::to_owned),
            req.force,
        )?
    };
    let recovery_path = local_safe(repo, INSTALL_JOURNAL)?;
    crate::repo::write_json(&recovery_path, &recovery)?;

    let index = repo.index_path(true)?;
    let prepared = match prepare_install(
        repo,
        &req,
        &old_files,
        &incoming,
        &index,
        &mut recovery,
        &recovery_path,
    ) {
        Ok(prepared) => prepared,
        Err(error) => {
            drop(fs::remove_file(&recovery_path));
            return Err(error);
        }
    };
    if let Err(error) = publish_commit(
        &prepared.current,
        &req,
        &prepared.previous_now,
        &prepared.incoming_now,
        &index,
        prepared.target,
        prepared.refs,
    ) {
        return rollback_failed_install(
            repo,
            recovery,
            &recovery_path,
            req.original_head,
            req.branch,
            error,
        );
    }
    fs::remove_file(&recovery_path)?;
    Ok(())
}

enum InstallRecovery {
    None,
    AlreadyInstalled,
    RolledBack,
}

fn recover_install(repo: &Repo) -> Result<InstallRecovery> {
    let path = local_safe(repo, INSTALL_JOURNAL)?;
    let Some(recovery) = read_install_journal(repo)? else {
        return Ok(InstallRecovery::None);
    };
    let _guard = crate::mutation::GitIndexLock::acquire(&repo.index_path(true)?)?;
    let _refs = repo.hold_overlay_head()?;
    let current_head = repo.overlay_head()?;
    ensure!(
        repo.branch(true, false)? == recovery.branch,
        "original overlay branch changed after interrupted pull installation"
    );
    if recovery.target_head.as_deref() == Some(current_head.as_str())
        && current_head != recovery.original_head
    {
        remove_if_exists(&local_safe(repo, PULL_STATE)?)?;
        fs::remove_file(path)?;
        return Ok(InstallRecovery::AlreadyInstalled);
    }
    ensure!(
        current_head == recovery.original_head,
        "original HEAD changed after interrupted pull installation; inspect pull-install.json"
    );
    recovery.restore(repo)?;
    remove_if_exists(&local_safe(repo, PULL_STATE)?)?;
    fs::remove_file(path)?;
    Ok(InstallRecovery::RolledBack)
}

impl BeforeInstall {
    fn validate(&self, repo: &Repo) -> Result<()> {
        Manifest::parse(&self.manifest)?;
        repo.with_layout(self.work.keys()).validate_work(&self.work)
    }
    fn capture(
        repo: &Repo,
        paths: BTreeSet<String>,
        original_head: String,
        target_head: Option<String>,
        branch: Option<String>,
        force: bool,
    ) -> Result<Self> {
        let index = repo.index_path(true)?;
        let mut before = Self {
            original_head,
            target_head,
            branch,
            manifest: fs::read(repo.root.join(MANIFEST))?,
            overlay_index: fs::read(&index)?,
            overlay_shared_indexes: shared_indexes(&index, |path| Ok(Some(fs::read(path)?)))?,
            ..Self::default()
        };
        before.snapshot_base(repo, paths, force)?;
        Ok(before)
    }

    fn snapshot_base(&mut self, repo: &Repo, paths: BTreeSet<String>, force: bool) -> Result<()> {
        let index = repo.index_path(false)?;
        self.base_index = optional_bytes(&index)?;
        self.base_shared_indexes = shared_indexes(&index, |path| Ok(Some(fs::read(path)?)))?;
        self.base_entries = repo.base(["ls-files", "--stage", "-z"])?;
        self.directories = crate::mutation::directory_state(repo, &paths)?;
        let mut work = WorkingFiles::new();
        for path in paths {
            work.insert(path.clone(), capture_work_path(repo, &path, force)?);
        }
        self.work = work;
        Ok(())
    }

    fn extend_paths(&mut self, repo: &Repo, paths: &BTreeSet<String>, force: bool) -> Result<()> {
        let missing: BTreeSet<String> = paths
            .iter()
            .filter(|p| !self.work.contains_key(*p))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let extra_dirs = crate::mutation::directory_state(repo, &missing)?;
        for (dir, existed) in extra_dirs {
            self.directories.entry(dir).or_insert(existed);
        }
        for path in missing {
            let value = capture_work_path(repo, &path, force)?;
            self.work.insert(path, value);
        }
        Ok(())
    }

    fn restore(self, repo: &Repo) -> Result<()> {
        let repo = &repo.with_layout(self.work.keys());
        let base_guard = crate::mutation::GitIndexLock::acquire(&repo.index_path(false)?)?;
        ensure!(
            repo.base(["ls-files", "--stage", "-z"])? == self.base_entries,
            "base index entries changed after pull began; resolve base index changes before aborting"
        );
        let manifest = Manifest::parse(&self.manifest)?;
        let index = repo.index_path(true)?;
        restore_shared_indexes(&index, &self.overlay_shared_indexes)?;
        restore_shared_indexes(&repo.index_path(false)?, &self.base_shared_indexes)?;
        let original_flags = saved_base_flags(repo, self.base_index.as_deref(), &self.work)?;
        ensure_not_symlink(&repo.root.join(MANIFEST))?;
        crate::mutation::restore_checkout(
            repo,
            &index,
            &Snapshot::regular(self.manifest),
            &self.overlay_index,
            &self.work,
            &self.directories,
        )?;
        repo.set_base_flags(
            original_flags
                .iter()
                .map(|(path, flag)| (path.as_str(), (*flag).into())),
            Some(&base_guard),
        )?;
        repo.protect(&ops::exclude_bytes(
            repo,
            Some(&manifest),
            !repo.detached(),
        )?)?;
        Ok(())
    }
}

fn saved_base_flags(
    repo: &Repo,
    bytes: Option<&[u8]>,
    work: &WorkingFiles,
) -> Result<Vec<(String, u8)>> {
    let Some(bytes) = bytes else {
        return Ok(Vec::new());
    };
    let index = repo.index_path(false)?;
    let temporary =
        tempfile::NamedTempFile::new_in(index.parent().context("index has no parent")?)?;
    fs::write(temporary.path(), bytes)?;
    let flags = repo.flag_bytes(Some(temporary.path()))?;
    ensure!(
        git::records(&flags).all(|row| row.len() >= 3 && row[1] == b' '),
        "invalid base flag record"
    );
    Ok(git::flag_records(&flags)
        .filter(|(path, _)| work.contains_key(*path))
        .map(|(path, flag)| (path.to_owned(), flag))
        .collect())
}
