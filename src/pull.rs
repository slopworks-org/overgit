use crate::{
    git,
    model::{Kind, MANIFEST, Manifest, WorkingFiles},
    mutation::{restore_shared_indexes, shared_indexes},
    ops,
    repo::{Repo, atomic_write, optional_bytes},
};
use anyhow::{Context as _, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::Path,
    sync::atomic::Ordering,
};

// Read each durable field the same way when starting and checking a pull.
// Keep the wire struct flat so Serde can stream large index byte arrays.
macro_rules! pull_session {
    ($repo:ident; $($field:ident: $ty:ty = $read:expr;)*) => {
        #[derive(serde::Serialize, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Session {
            version: u32,
            started_at_unix: u64,
            $($field: $ty,)*
            work: WorkingFiles,
        }
        impl Session {
            fn capture($repo: &Repo, manifest: &Manifest) -> Result<Self> {
                let files = $repo.managed_files(manifest)?;
                let $repo = &$repo.with_layout(files.keys());
                Ok(Self {
                    version: 1, started_at_unix: crate::repo::unix_seconds()?,
                    $($field: $read,)*
                    work: $repo.working_files(files.into_keys())?,
                })
            }
            fn original_unchanged(&self, $repo: &Repo) -> Result<bool> {
                Ok($(self.$field == $read)&&*)
            }
        }
    }
}
pull_session! {
    repo;
    head: String = repo.overlay_head()?;
    branch: Option<String> = repo.branch(true, false)?;
    refs: BTreeMap<String, Reference> = refs(repo)?;
    manifest: Vec<u8> = fs::read(repo.root.join(MANIFEST))?;
    index: Vec<u8> = fs::read(repo.index_path(true)?)?;
    base_head: Option<String> = repo.head(false)?;
    base_index: Option<Vec<u8>> = optional_bytes(&repo.index_path(false)?)?;
}
impl Session {
    fn same_refs(&self, repo: &Repo) -> Result<bool> {
        Ok(self.head == repo.overlay_head()?
            && self.branch == repo.branch(true, false)?
            && self.refs == refs(repo)?)
    }
    fn ensure_unchanged(&self, repo: &Repo) -> Result<()> {
        let repo = &repo.with_layout(self.work.keys());
        ensure!(self.version == 1, "unsupported pending pull version");
        ensure!(
            self.original_unchanged(repo)?,
            "original repository changed while pull was pending; preserve those changes, then abort this pull and retry"
        );
        for (path, value) in &self.work {
            ensure!(
                repo.work(path)? == *value,
                "original worktree changed at {path:?}; preserve that edit, then abort this pull and retry"
            );
        }
        Ok(())
    }
}

pub(crate) fn archived_session_timestamp(bytes: &[u8]) -> Result<u64> {
    let session: Session = serde_json::from_slice(bytes)?;
    ensure!(session.version == 1, "unsupported archived pull version");
    Ok(session.started_at_unix)
}

pub fn state_summary(repo: &Repo) -> Result<Option<serde_json::Value>> {
    let directory = session_dir(repo)?;
    if !directory.exists() {
        return Ok(None);
    }
    let state = read_session(repo)?;
    let checkout = open_checkout(repo)?;
    Ok(Some(serde_json::json!({
        "checkout": checkout.root,
        "original_head": state.head,
        "started_at_unix": state.started_at_unix,
        "operation": operation(&checkout)?,
        "install_interrupted": directory.join("install.json").exists(),
    })))
}

pub fn run(repo: &Repo, args: &[String]) -> Result<i32> {
    repo.require_mounted()?;
    match args.first().map(String::as_str) {
        Some(option @ ("--continue" | "--abort" | "--status")) => {
            ensure!(args.len() == 1, "pull {option} takes no extra arguments");
            return match option {
                "--continue" => continue_pull(repo),
                "--abort" => abort_pull(repo),
                _ => status(repo),
            };
        }
        Some("--git") => {
            ensure!(args.len() > 1, "pull --git requires Git arguments");
            read_session(repo)?;
            return open_checkout(repo)?.passthrough(&args[1..]);
        }
        _ => {}
    }
    let directory = session_dir(repo)?;
    ensure!(
        !directory.exists(),
        "a pull is already pending; inspect it with overgit pull --status, continue with overgit pull --continue, or abort with overgit pull --abort"
    );
    let previous = repo.manifest()?;
    ops::validate_overlay(repo, &previous)?;
    let dirty = repo.overlay(["status", "--porcelain", "--untracked-files=no"])?;
    ensure!(
        dirty.is_empty(),
        "overlay has uncommitted changes; commit them before pull"
    );
    check_reference_targets(repo)?;
    let state = Session::capture(repo, &previous)?;
    let arguments = normalize_arguments(repo, args)?;
    let local = repo.local("");
    fs::create_dir_all(&local)?;
    let setup = tempfile::Builder::new()
        .prefix("pull-setup-")
        .tempdir_in(local)?;
    temporary_checkout(repo, setup.path())?;
    crate::repo::write_json(&setup.path().join("session.json"), &state)?;
    fs::rename(setup.path(), &directory)?;
    let checkout = open_checkout(repo)?;
    let code = user_git(&checkout, "pull", &arguments)?;
    if code != 0 {
        if operation(&checkout)?.is_some() {
            return Ok(report_pending(repo, &checkout));
        }
        retire_session(repo)?;
        return Ok(code);
    }
    complete(repo, &checkout, &state)
}

fn session_dir(repo: &Repo) -> Result<std::path::PathBuf> {
    let directory = repo.local("pull");
    crate::repo::ensure_not_symlink(&directory)?;
    Ok(directory)
}
fn retire_session(repo: &Repo) -> Result<()> {
    let retired = tempfile::Builder::new()
        .prefix("pull-finished-")
        .tempdir_in(repo.local(""))?;
    fs::rename(session_dir(repo)?, retired.path())?;
    Ok(retired.close()?)
}
fn read_session(repo: &Repo) -> Result<Session> {
    let path = session_dir(repo)?.join("session.json");
    crate::repo::ensure_not_symlink(&path)?;
    let state: Session =
        serde_json::from_slice(&fs::read(path).context("no readable pending pull session")?)?;
    ensure!(state.version == 1, "unsupported pending pull version");
    Manifest::parse(&state.manifest)?;
    let repo = &repo.with_layout(state.work.keys());
    repo.validate_work(&state.work)?;
    Ok(state)
}
fn open_checkout(repo: &Repo) -> Result<Repo> {
    let root = session_dir(repo)?.join("tree");
    Repo::isolated(&root)
}
fn operation(checkout: &Repo) -> Result<Option<&'static str>> {
    let metadata = overlay_git_dir(checkout)?;
    for (marker, name) in [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "manual"),
        ("REVERT_HEAD", "manual"),
        ("sequencer", "manual"),
    ] {
        if metadata.join(marker).exists() {
            return Ok(Some(name));
        }
    }
    Ok((!checkout
        .overlay(["status", "--porcelain", "--untracked-files=no"])?
        .is_empty())
    .then_some("changes"))
}
fn report_pending(repo: &Repo, checkout: &Repo) -> i32 {
    if !crate::QUIET.load(Ordering::Relaxed) {
        crate::format::println_labeled(
            "",
            "info:",
            crate::format::Style::Info,
            &format!("pull is pending in {}", checkout.root.display()),
        );
        crate::format::println_labeled(
            "  ",
            "hint:",
            crate::format::Style::Hint,
            &format!(
                "edit files there, stage with overgit -C \"{}\" pull --git add <path>, then run overgit pull --continue",
                repo.root.display()
            ),
        );
        crate::format::println_labeled(
            "  ",
            "hint:",
            crate::format::Style::Hint,
            "overgit pull --abort leaves the original repository unchanged and archives the isolated work",
        );
    }
    3
}
fn user_git(checkout: &Repo, name: &str, arguments: &[String]) -> Result<i32> {
    let quiet = (name == "pull" && crate::QUIET.load(Ordering::Relaxed)).then_some("--quiet");
    checkout.passthrough(
        [name]
            .into_iter()
            .chain(quiet)
            .chain(arguments.iter().map(String::as_str)),
    )
}
fn status(repo: &Repo) -> Result<i32> {
    let summary = state_summary(repo)?.context("no pull is pending")?;
    crate::say!("{}", serde_json::to_string_pretty(&summary)?);
    open_checkout(repo)?.passthrough(["status", "--short"])
}
fn continue_pull(repo: &Repo) -> Result<i32> {
    let state = read_session(repo)?;
    let checkout = open_checkout(repo)?;
    if recover_install(repo)? {
        retire_session(repo)?;
        return Ok(0);
    }
    state.ensure_unchanged(repo)?;
    let unmerged = checkout.overlay(["ls-files", "--unmerged", "-z"])?;
    if !unmerged.is_empty() {
        return Ok(report_pending(repo, &checkout));
    }
    let code = match operation(&checkout)? {
        Some("merge") => user_git(&checkout, "commit", &["--no-edit".into()])?,
        Some("rebase") => user_git(&checkout, "rebase", &["--continue".into()])?,
        Some("changes") => user_git(
            &checkout,
            "commit",
            &["-m".into(), "overgit: complete isolated pull".into()],
        )?,
        _ => 0,
    };
    if code != 0 || operation(&checkout)?.is_some() {
        return Ok(report_pending(repo, &checkout));
    }
    complete(repo, &checkout, &state)
}
fn complete(repo: &Repo, checkout: &Repo, state: &Session) -> Result<i32> {
    if operation(checkout)?.is_some() {
        return Ok(report_pending(repo, checkout));
    }
    state.ensure_unchanged(repo)?;
    ensure!(
        checkout.branch(true, false)? == state.branch,
        "isolated checkout changed branch; restore its original branch before continuing"
    );
    let isolated_refs = refs(checkout)?;
    let other_branch =
        |name: &str| name.starts_with("refs/heads/") && Some(name) != state.branch.as_deref();
    ensure!(
        state
            .refs
            .iter()
            .filter(|(name, _)| other_branch(name))
            .eq(isolated_refs.iter().filter(|(name, _)| other_branch(name))),
        "isolated checkout changed unrelated branches; restore them before continuing"
    );
    let value = checkout
        .indexed(MANIFEST, true)?
        .context("pulled overlay has no manifest")?;
    let manifest = value.manifest("pulled manifest")?;
    ops::validate_overlay(checkout, &manifest)?;
    let previous = repo.manifest()?;
    install(repo, checkout, state, &previous, &value.data, &manifest)?;
    retire_session(repo)?;
    Ok(0)
}
fn abort_pull(repo: &Repo) -> Result<i32> {
    ensure!(session_dir(repo)?.is_dir(), "no pull is pending");
    if recover_install(repo)? {
        crate::say!(
            "pull was already installed before interruption; preserving the installed result"
        );
    }
    let parent = repo.local("backups");
    crate::repo::ensure_not_symlink(&parent)?;
    fs::create_dir_all(&parent)?;
    let backup = tempfile::Builder::new()
        .prefix("pull-aborted-")
        .tempdir_in(&parent)?
        .keep();
    fs::remove_dir(&backup)?;
    fs::rename(session_dir(repo)?, &backup)?;
    crate::say!(
        "aborted pull; isolated files preserved in {}",
        backup.display()
    );
    Ok(0)
}
fn normalize_arguments(repo: &Repo, args: &[String]) -> Result<Vec<String>> {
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
                | "--strategy"
                | "-s"
                | "--strategy-option"
                | "-X"
                | "--refmap"
                | "--negotiation-tip"
                | "--recurse-submodules-default"
        );
        index += if takes_value { 2 } else { 1 };
    }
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
    Ok(result)
}

fn temporary_checkout(repo: &Repo, directory: &Path) -> Result<Repo> {
    let root = directory.join("tree");
    fs::create_dir(&root)?;
    // A disposable base lets the normal path validator inspect the temporary overlay.
    // Source base files are never copied, checked out or modified here.
    git::run(&root, ["init", "--quiet"])?;
    fs::create_dir(root.join(".overgit"))?;
    let scratch = tempfile::tempdir()?;
    let mut separate_git_dir = std::ffi::OsString::from("--separate-git-dir=");
    separate_git_dir.push(root.join(crate::repo::OVERLAY_GIT_DIR));
    git::checked(
        git::command(&root)
            .args(["clone", "--shared", "--no-checkout", "--origin", "origin"])
            .arg(separate_git_dir)
            .arg("--")
            .arg(repo.overlay_dir())
            .arg(scratch.path().join("checkout")),
        None,
    )?;
    drop(scratch);
    let checkout = Repo::isolated(&root)?;
    let unset = git::output(
        checkout
            .overlay_cmd()
            .args(["config", "--local", "--unset-all", "core.worktree"]),
        None,
    )?;
    ensure!(
        unset.status.success() || unset.status.code() == Some(5),
        "cannot clear temporary overlay core.worktree"
    );
    // clone's origin and tracking refs refer to the source checkout. Replace them with
    // the source's actual configuration and refs before asking Git to pull.
    checkout.overlay(["config", "--remove-section", "remote.origin"])?;
    copy_configuration(repo, &checkout)?;
    for (name, _) in refs(&checkout)? {
        checkout.overlay(["update-ref", "--no-deref", "-d", &name])?;
    }
    let originals = refs(repo)?;
    for (name, reference) in &originals {
        if reference.symbolic.is_empty() {
            checkout.overlay(["update-ref", name, &reference.oid])?;
        }
    }
    for (name, reference) in &originals {
        if !reference.symbolic.is_empty() {
            checkout.overlay(["symbolic-ref", name, &reference.symbolic])?;
        }
    }
    if let Some(branch) = repo.branch(true, false)? {
        checkout.overlay(["symbolic-ref", "HEAD", &branch])?;
    } else {
        let head = repo.overlay_head()?;
        checkout.overlay(["update-ref", "--no-deref", "HEAD", &head])?;
    }
    checkout.overlay(["reset", "--hard", "HEAD"])?;
    Ok(checkout)
}

fn copy_configuration(source: &Repo, destination: &Repo) -> Result<()> {
    let data = source.overlay(["config", "--null", "--list", "--includes"])?;
    for row in data.split(|byte| *byte == 0).filter(|row| !row.is_empty()) {
        let (key, value) = row
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or((row, &[][..]), |newline| {
                (&row[..newline], &row[newline + 1..])
            });
        let key = std::str::from_utf8(key)?;
        if skip_configuration(key) {
            continue;
        }
        if key.starts_with("remote.")
            && key
                .rsplit_once('.')
                .is_some_and(|(_, field)| matches!(field, "url" | "pushurl"))
        {
            continue;
        }
        destination.overlay(["config", "--add", "--", key, std::str::from_utf8(value)?])?;
    }
    copy_remote_urls(source, destination)?;
    destination.overlay(["config", "core.bare", "false"])?;
    // Pull isolation includes hooks. User hooks can explicitly target the shared tree,
    // so they must not run as an incidental side effect of this disposable checkout.
    destination.overlay(["config", "core.hooksPath", "/dev/null"])?;
    Ok(())
}

fn copy_remote_urls(source: &Repo, destination: &Repo) -> Result<()> {
    let remotes = git::text(source.overlay(["remote"])?)?;
    for remote in remotes.lines() {
        // Let Git expand insteadOf aliases before interpreting relative local paths.
        let urls = git::text(source.overlay(["remote", "get-url", "--all", remote])?)?;
        for url in urls.lines() {
            let url = if !url.contains(':') && !Path::new(url).is_absolute() {
                source
                    .root
                    .join(url)
                    .to_str()
                    .context("non-UTF-8 remote path")?
                    .to_owned()
            } else {
                url.to_owned()
            };
            destination.overlay(["config", "--add", &format!("remote.{remote}.url"), &url])?;
        }
    }
    Ok(())
}

fn skip_configuration(key: &str) -> bool {
    key.starts_with("include.")
        || key.starts_with("includeif.")
        || key.starts_with("extensions.")
        || matches!(
            key,
            "core.repositoryformatversion"
                | "core.bare"
                | "core.worktree"
                | "core.hookspath"
                | "core.fsmonitor"
                | "core.splitindex"
                | "core.sparsecheckout"
                | "core.sparsecheckoutcone"
                | "core.excludesfile"
                | "extensions.worktreeconfig"
                | "extensions.objectformat"
        )
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Reference {
    oid: String,
    symbolic: String,
}
fn refs(repo: &Repo) -> Result<BTreeMap<String, Reference>> {
    let text = git::text(repo.overlay([
        "for-each-ref",
        "--format=%(refname)%09%(objectname)%09%(symref)",
    ])?)?;
    text.lines()
        .map(|line| {
            let fields: Vec<_> = line.split('\t').collect();
            ensure!(fields.len() == 3, "invalid Git ref record");
            let symbolic = if fields[2].is_empty() {
                String::new()
            } else {
                git::text(repo.overlay(["symbolic-ref", "--no-recurse", fields[0]])?)?
            };
            Ok((
                fields[0].to_owned(),
                Reference {
                    oid: fields[1].to_owned(),
                    symbolic,
                },
            ))
        })
        .collect()
}
fn check_reference_targets(repo: &Repo) -> Result<()> {
    // for-each-ref omits dangling symbolic refs on files and reftable. Git's
    // connectivity check includes these names even when they have no object ID.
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
fn overlay_git_dir(repo: &Repo) -> Result<std::path::PathBuf> {
    Ok(git::text(repo.overlay(["rev-parse", "--absolute-git-dir"])?)?.into())
}

type Managed = BTreeMap<String, Kind>;

fn preflight(repo: &Repo, previous: &Manifest, incoming: &Manifest) -> Result<(Managed, Managed)> {
    let old_files = repo.managed_files(previous)?;
    let files = repo.managed_files(incoming)?;
    let repo = &repo.with_layout(old_files.keys().chain(files.keys()));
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
            repo.staged_base_safe(path)?;
        }
        // An obstruction must fail before any original refs, indexes or files change.
        repo.work(path)?;
        if *kind == Kind::Add || (*kind == Kind::Replace && repo.index_file(path, false)?.is_none())
        {
            ensure!(
                !path.contains('\n') && !path.ends_with('\r'),
                "added path cannot be represented in Git exclude at {path:?}"
            );
        }
    }
    Ok((old_files, files))
}

struct Publication {
    original: String,
    head: String,
    commands: String,
}
impl Publication {
    fn import(repo: &Repo, checkout: &Repo, state: &Session) -> Result<Self> {
        let old_refs = &state.refs;
        check_reference_targets(checkout)?;
        let new_refs = refs(checkout)?;
        let new_head = checkout.overlay_head()?;
        // Side refs may reference commits and tags unreachable from the new HEAD.
        let source = checkout.overlay_dir();
        let fetch = |oid: &str| {
            git::checked(
                repo.overlay_cmd()
                    .args([
                        "fetch",
                        "--quiet",
                        "--no-tags",
                        "--no-write-fetch-head",
                        "--no-auto-maintenance",
                        "--",
                    ])
                    .arg(&source)
                    .arg(oid),
                None,
            )
        };
        fetch(&new_head)?;
        let mut commands = format!("update HEAD {new_head} {}\n", state.head);
        for (name, reference) in &new_refs {
            if Some(name) == state.branch.as_ref() {
                continue; // Updating HEAD also updates the checked-out branch.
            }
            let old = old_refs.get(name);
            if !reference.symbolic.is_empty() {
                let target = &reference.symbolic;
                match old {
                    None => writeln!(commands, "symref-create {name} {target}")?,
                    Some(r) if r.symbolic.is_empty() => {
                        writeln!(commands, "symref-update {name} {target} oid {}", r.oid)?;
                    }
                    Some(r) if &r.symbolic != target => {
                        writeln!(commands, "symref-update {name} {target} ref {}", r.symbolic)?;
                    }
                    Some(_) => {}
                }
                continue;
            }
            if old.is_none_or(|old| old.oid != reference.oid) {
                fetch(&reference.oid)?;
            }
            if old != Some(reference) {
                let previous =
                    old.map_or_else(|| "0".repeat(reference.oid.len()), |old| old.oid.clone());
                writeln!(
                    commands,
                    "option no-deref\nupdate {name} {} {previous}",
                    reference.oid
                )?;
            }
        }
        for (name, reference) in old_refs {
            if !new_refs.contains_key(name) {
                if reference.symbolic.is_empty() {
                    writeln!(commands, "option no-deref\ndelete {name} {}", reference.oid)?;
                } else {
                    writeln!(commands, "symref-delete {name} {}", reference.symbolic)?;
                }
            }
        }
        Ok(Self {
            original: state.head.clone(),
            head: new_head,
            commands,
        })
    }
}

fn is_overlay_ancestor(repo: &Repo, ancestor: &str, descendant: &str) -> Result<bool> {
    let out = git::output(
        repo.overlay_cmd()
            .args(["merge-base", "--is-ancestor", ancestor, descendant]),
        None,
    )?;
    ensure!(
        out.status.success() || out.status.code() == Some(1),
        "cannot verify overlay pull ancestry:\n{}",
        String::from_utf8_lossy(&out.stderr).trim_end()
    );
    Ok(out.status.success())
}

fn install(
    repo: &Repo,
    checkout: &Repo,
    state: &Session,
    previous: &Manifest,
    bytes: &[u8],
    manifest: &Manifest,
) -> Result<()> {
    preflight(repo, previous, manifest)?;
    let publication = Publication::import(repo, checkout, state)?;
    let original_reachable = is_overlay_ancestor(repo, &publication.original, &publication.head)?;
    // Native Git may commit or stage paths during fetch. Journal the same
    // post-fetch mask membership that will be installed or released.
    let (old_files, incoming) = preflight(repo, previous, manifest)?;
    let paths: BTreeSet<_> = old_files.keys().chain(incoming.keys()).cloned().collect();
    let repo = &repo.with_layout(&paths);
    let mut recovery = BeforeInstall::capture(repo, paths, publication.original.clone())?;
    ensure!(
        recovery.overlay_index == state.index
            && recovery.manifest == state.manifest
            && state.same_refs(repo)?,
        "original overlay changed during import; preserve its edits and abort this pull"
    );
    let recovery_path = session_dir(repo)?.join("install.json");
    crate::repo::write_json(&recovery_path, &recovery)?;
    let index = repo.index_path(true)?;
    let mut prepare = || -> Result<_> {
        let target =
            tempfile::NamedTempFile::new_in(index.parent().context("index has no parent")?)?;
        repo.overlay([
            "read-tree",
            &format!("--index-output={}", target.path().display()),
            &publication.head,
        ])?;
        // read-tree changes only the overlay index. A concurrent base commit can
        // still change which working leaves we must journal before touching them.
        let current = Repo::discover(&repo.root)?;
        let (previous_now, incoming_now) = preflight(&current, previous, manifest)?;
        let paths: BTreeSet<_> = previous_now
            .keys()
            .chain(incoming_now.keys())
            .cloned()
            .collect();
        if previous_now != old_files
            || incoming_now != incoming
            || current.base(["ls-files", "--stage", "-z"])? != recovery.base_entries
        {
            recovery.snapshot_base(&current.with_layout(&paths), paths.clone())?;
            crate::repo::write_json(&recovery_path, &recovery)?;
        }
        let guard = crate::mutation::GitIndexLock::acquire(&index)?;
        let refs = git::RefTransaction::prepare(repo.overlay_cmd(), &publication.commands)
            .context("cannot prepare overlay references (symbolic changes require Git symref transaction support)")?;
        ensure!(
            fs::read(&index)? == state.index
                && state.same_refs(repo)?
                && fs::read(repo.root.join(MANIFEST))? == state.manifest,
            "original overlay changed before index installation; preserve its edits and abort this pull"
        );
        Ok((target, guard, refs, current, previous_now, incoming_now))
    };
    let (target, _guard, refs, current, previous_now, incoming_now) = match prepare() {
        Ok(pair) => pair,
        Err(error) => {
            fs::remove_file(&recovery_path)?;
            return Err(error);
        }
    };
    let publish = || -> Result<()> {
        target.persist(&index)?;
        let paths = previous_now.keys().chain(incoming_now.keys());
        let repo = &current.with_layout(paths);
        let mut released = Vec::new();
        for path in previous_now
            .keys()
            .filter(|path| !incoming_now.contains_key(*path))
        {
            released.push((path, repo.indexed(path, false)?));
        }
        released.sort_by_key(|(_, base)| base.is_some());
        for (path, base) in released {
            repo.replace_managed_with_head_policy(
                previous,
                path,
                base.as_ref(),
                None,
                false,
                original_reachable,
            )?;
            repo.skip(path, false)?;
        }
        atomic_write(&repo.root.join(MANIFEST), bytes)?;
        ops::reconcile_pull(repo, manifest, &incoming_now, original_reachable)?;
        refs.commit()
    };
    if let Err(error) = publish() {
        let _refs = repo.hold_overlay_head()?;
        ensure!(
            repo.overlay_head()? == state.head && repo.branch(true, false)? == state.branch,
            "{error:#}; overlay HEAD changed, preserve the installation journal for recovery"
        );
        return match recovery.restore(repo) {
            Ok(()) => {
                fs::remove_file(&recovery_path)?;
                Err(error.context("pull could not be installed; original overlay state was restored"))
            },
            Err(rollback) => Err(error.context(format!("pull could not be installed; rollback also failed ({rollback:#}); previous content remains in overlay commit {} and rescued files are under .overgit/local/backups", publication.original))),
        };
    }
    Ok(())
}

fn recover_install(repo: &Repo) -> Result<bool> {
    let path = session_dir(repo)?.join("install.json");
    if !path.exists() {
        return Ok(false);
    }
    crate::repo::ensure_not_symlink(&path)?;
    let recovery: BeforeInstall = crate::repo::read_json(&path)?;
    let state = read_session(repo)?;
    let checkout = open_checkout(repo)?;
    let _guard = crate::mutation::GitIndexLock::acquire(&repo.index_path(true)?)?;
    let _refs = repo.hold_overlay_head()?;
    let current_head = repo.overlay_head()?;
    let target_head = checkout.overlay_head()?;
    let current_refs = refs(repo)?;
    ensure!(
        repo.branch(true, false)? == state.branch,
        "original overlay branch changed after interrupted pull installation"
    );
    if current_head == target_head
        && current_refs == refs(&checkout)?
        && (current_head != state.head || current_refs != state.refs)
    {
        // Ref installation is the final transaction. Its completed target proves that
        // files were installed before interruption; preserve any later user edits.
        return Ok(true);
    }
    ensure!(
        current_head == recovery.head && current_refs == state.refs,
        "original refs changed after interrupted pull installation; preserve this session before manual recovery"
    );
    recovery.restore(repo)?;
    fs::remove_file(path)?;
    Ok(false)
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct BeforeInstall {
    head: String,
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
    exclude: Option<Vec<u8>>,
}
impl BeforeInstall {
    fn capture(repo: &Repo, paths: BTreeSet<String>, head: String) -> Result<Self> {
        let index = repo.index_path(true)?;
        let mut before = Self {
            head,
            manifest: fs::read(repo.root.join(MANIFEST))?,
            overlay_index: fs::read(&index)?,
            overlay_shared_indexes: shared_indexes(&index, |path| Ok(Some(fs::read(path)?)))?,
            exclude: optional_bytes(&repo.common.join("info/exclude"))?,
            ..Self::default()
        };
        before.snapshot_base(repo, paths)?;
        Ok(before)
    }
    fn snapshot_base(&mut self, repo: &Repo, paths: BTreeSet<String>) -> Result<()> {
        let index = repo.index_path(false)?;
        self.base_index = optional_bytes(&index)?;
        self.base_shared_indexes = shared_indexes(&index, |path| Ok(Some(fs::read(path)?)))?;
        self.base_entries = repo.base(["ls-files", "--stage", "-z"])?;
        self.directories = crate::mutation::directory_state(repo, &paths)?;
        self.work = repo.working_files(paths)?;
        Ok(())
    }
    fn restore(self, repo: &Repo) -> Result<()> {
        let repo = &repo.with_layout(self.work.keys());
        let base_guard = crate::mutation::GitIndexLock::acquire(&repo.index_path(false)?)?;
        ensure!(
            repo.base(["ls-files", "--stage", "-z"])? == self.base_entries,
            "base index entries changed after pull installation began; preserve the pull recovery session before retrying"
        );
        let manifest = Manifest::parse(&self.manifest)?;
        let index = repo.index_path(true)?;
        restore_shared_indexes(&index, &self.overlay_shared_indexes)?;
        restore_shared_indexes(&repo.index_path(false)?, &self.base_shared_indexes)?;
        let original_flags = saved_base_flags(repo, self.base_index.as_deref(), &self.work)?;
        // External staging after interruption can hold the only copy of new bytes.
        // Rescue payloads before replacing their last index reference. Parsing the
        // index also refuses an unresolved external merge before changing files.
        repo.restore_objects(&BTreeMap::new(), repo.overlay_snapshots(false)?)?;
        crate::repo::ensure_not_symlink(&repo.root.join(MANIFEST))?;
        crate::mutation::restore_checkout(
            repo,
            &index,
            &crate::model::Snapshot::regular(self.manifest),
            &self.overlay_index,
            &self.work,
            &self.directories,
        )?;
        // Restore only owned paths on the current index, preserving unrelated flags
        // even if a Git index lock or another interruption makes recovery retry.
        repo.set_base_flags(
            original_flags
                .iter()
                .map(|(path, flag)| (path.as_str(), (*flag).into())),
            Some(&base_guard),
        )?;
        // Other worktrees and manual ignore rules can change while recovery waits.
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
    let mut saved = Vec::new();
    for row in git::records(&flags) {
        if let Some(path) = row.get(2..).and_then(|p| str::from_utf8(p).ok())
            && work.contains_key(path)
        {
            ensure!(row.len() >= 3 && row[1] == b' ', "invalid base flag record");
            saved.push((path.to_owned(), row[0]));
        }
    }
    Ok(saved)
}
