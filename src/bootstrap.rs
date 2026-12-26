use crate::{
    git,
    model::{MANIFEST, Manifest},
    ops,
    repo::{
        LEGACY_OVERLAY_GIT_DIR, OVERLAY_GIT_DIR, Repo, atomic_write, ensure_not_symlink,
        read_gitfile_target,
    },
};
use anyhow::{Context as _, Result, ensure};
use std::{
    ffi::{OsStr, OsString},
    fmt::Write as _,
    fs,
    io::Read as _,
    os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _},
    path::{Path, PathBuf},
};

const OVERLAY_EXCLUDES: [&[u8]; 4] = [
    b"/.git",
    b"/.overgit/gitdir",
    b"/.overgit/.git",
    b"/.overgit/local/",
];
const HOOK_BEGIN: &str = "# BEGIN overgit managed hook";
const HOOK_END: &str = "# END overgit managed hook";
const MANAGED_HOOKS: [&str; 3] = ["post-merge", "post-checkout", "post-rewrite"];

pub fn init(cwd: &Path, remote: Option<&str>, branch: &str) -> Result<i32> {
    let repo = Repo::discover(cwd)?;
    let _lock = repo.lock()?;
    repo.assert_idle()?;
    repo.base(["check-ref-format", "--branch", branch])?;
    let remote = remote.map(|remote| remote_url(cwd, remote)).transpose()?;
    repo.assert_no_external_worktree()?;
    ensure!(!repo.overlay_dir().exists(), "an overlay already exists");
    empty_overlay_directory(&repo)?;
    let protection = ops::exclude_bytes(&repo, Some(&Manifest::default()), true)?;
    repo.protect(&protection)?;
    git::checked(
        repo.overlay_cmd()
            .args(["init", "--initial-branch", branch]),
        None,
    )?;
    configure(&repo)?;
    if let Some(remote) = remote {
        repo.overlay(["remote", "add", "origin", &remote])?;
        repo.overlay(["config", &format!("branch.{branch}.remote"), "origin"])?;
        repo.overlay([
            "config",
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{branch}"),
        ])?;
    }
    repo.save_manifest(&Manifest::default())?;
    crate::commit::initialize(&repo)?;
    crate::say!("created overlay on branch {branch}");
    Ok(0)
}

pub fn configure(repo: &Repo) -> Result<()> {
    let root = repo
        .root
        .to_str()
        .context("non-UTF-8 repository roots are unsupported")?;
    let worktree = if repo.overlay_dir().is_file() {
        root
    } else {
        "../.."
    };
    let scoped = git::checked(
        repo.overlay_cmd()
            .args(["config", "--show-scope", "--null", "--list"]),
        None,
    )?;
    let mut local = std::collections::HashMap::<Vec<u8>, Vec<u8>>::new();
    let mut wt = std::collections::HashMap::<Vec<u8>, Vec<u8>>::new();
    let mut fields = scoped.split(|&b| b == 0);
    while let Some(scope) = fields.next() {
        if scope.is_empty() {
            break;
        }
        let Some(entry) = fields.next() else {
            break;
        };
        let (key, value) = match entry.iter().position(|&b| b == b'\n') {
            Some(pos) => (&entry[..pos], &entry[pos + 1..]),
            None => (entry, &b""[..]),
        };
        match scope {
            b"local" => {
                local.insert(key.to_vec(), value.to_vec());
            }
            b"worktree" => {
                wt.insert(key.to_vec(), value.to_vec());
            }
            _ => {}
        }
    }
    let mut modified = false;
    if local.get(b"core.bare".as_slice()).map(Vec::as_slice) != Some(b"false") {
        repo.overlay(["config", "core.bare", "false"])?;
        modified = true;
    }
    if local
        .get(b"extensions.worktreeconfig".as_slice())
        .map(Vec::as_slice)
        != Some(b"true")
    {
        repo.overlay(["config", "extensions.worktreeConfig", "true"])?;
        modified = true;
    }
    if wt.get(b"core.worktree".as_slice()).map(Vec::as_slice) != Some(worktree.as_bytes()) {
        repo.overlay(["config", "--worktree", "core.worktree", worktree])?;
        modified = true;
    }
    // core.worktree is per checkout, never shared with linked overlay worktrees.
    if local.contains_key(b"core.worktree".as_slice()) {
        let result = git::output(
            repo.overlay_cmd()
                .args(["config", "--local", "--unset-all", "core.worktree"]),
            None,
        )?;
        ensure!(
            result.status.success() || result.status.code() == Some(5),
            "cannot remove shared overlay core.worktree"
        );
        modified = true;
    }
    if local
        .get(b"status.showuntrackedfiles".as_slice())
        .map(Vec::as_slice)
        != Some(b"no")
    {
        repo.overlay(["config", "status.showUntrackedFiles", "no"])?;
        modified = true;
    }
    if modified {
        repo.invalidate_overlay();
    }
    if let Some((path, content)) = overlay_excludes(repo)? {
        atomic_write(&path, &content)?;
    }
    Ok(())
}

pub fn overlay_excludes(repo: &Repo) -> Result<Option<(PathBuf, Vec<u8>)>> {
    let common = repo.overlay_common()?;
    let exclude = common.join("info/exclude");
    ensure_not_symlink(&exclude)?;
    let mut content = crate::repo::optional_bytes(&exclude)?.unwrap_or_default();
    let original_len = content.len();
    for pattern in OVERLAY_EXCLUDES {
        if !content
            .split(|byte| *byte == b'\n')
            .any(|line| line == pattern)
        {
            if !content.is_empty() && !content.ends_with(b"\n") {
                content.push(b'\n');
            }
            content.extend_from_slice(pattern);
            content.push(b'\n');
        }
    }
    Ok((content.len() != original_len).then_some((exclude, content)))
}

fn empty_overlay_directory(repo: &Repo) -> Result<PathBuf> {
    ensure!(
        repo.base(["rev-parse", "--show-superproject-working-tree"])?
            .is_empty(),
        "submodule overlays are unsupported"
    );
    let destination = repo.root.join(".overgit");
    ensure_not_symlink(&destination)?;
    if destination.exists() {
        ensure!(
            fs::read_dir(&destination)?.next().is_none(),
            "nonempty .overgit directory; refusing to overwrite it"
        );
    } else {
        fs::create_dir(&destination)?;
    }
    Ok(destination)
}
fn clone_origin(repo: &Repo, overlay: bool) -> Result<String> {
    let remotes = git::text(git::checked(repo.command(overlay).arg("remote"), None)?)?;
    let remote = if remotes.lines().any(|r| r == "origin") {
        "origin"
    } else {
        let mut names = remotes.lines();
        let name = names.next().context("existing repository has no origin")?;
        ensure!(
            names.next().is_none(),
            "existing repository has multiple remotes and no origin"
        );
        name
    };
    git::text(git::checked(
        repo.command(overlay).args(["remote", "get-url", remote]),
        None,
    )?)
}

fn is_remote_url(url: &str) -> bool {
    !Path::new(url).is_absolute()
        && url
            .split('/')
            .next()
            .is_some_and(|segment| segment.contains(':'))
}

fn remote_url(cwd: &Path, url: &str) -> Result<String> {
    ensure!(!url.is_empty(), "remote URL must not be empty");
    if is_remote_url(url) || Path::new(url).is_absolute() {
        return Ok(url.to_owned());
    }
    let cwd = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        cwd.canonicalize()?
    };
    Ok(cwd
        .join(url)
        .to_str()
        .context("non-UTF-8 remote path")?
        .to_owned())
}

fn resolve_overlay_clone_url(cwd: &Path, url: &str) -> Result<String> {
    let resolved = remote_url(cwd, url)?;
    if is_remote_url(&resolved) {
        return Ok(resolved);
    }
    local_clone_source(Path::new(&resolved))?
        .to_str()
        .context("non-UTF-8 remote path")
        .map(str::to_owned)
}

fn has_gitfile_prefix(path: &Path) -> Result<bool> {
    const PREFIX: &[u8] = b"gitdir: ";
    let mut file = fs::File::open(path)?;
    let mut buf = [0u8; PREFIX.len()];
    let mut read = 0;
    while read < PREFIX.len() {
        match file.read(&mut buf[read..])? {
            0 => return Ok(false),
            n => read += n,
        }
    }
    Ok(buf == PREFIX)
}

fn strip_trailing_eol(mut bytes: &[u8]) -> &[u8] {
    while let Some(rest) = bytes
        .strip_suffix(b"\n")
        .or_else(|| bytes.strip_suffix(b"\r"))
    {
        bytes = rest;
    }
    bytes
}

fn gitfile_target_if_valid(path: &Path) -> Result<Option<PathBuf>> {
    ensure_not_symlink(path)?;
    if !has_gitfile_prefix(path)? {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    let line = strip_trailing_eol(&bytes);
    let Some(raw) = line.strip_prefix(b"gitdir: ") else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let target = Path::new(OsStr::from_bytes(raw));
    let resolved = if target.is_absolute() {
        target.to_path_buf()
    } else {
        path.parent().context("gitfile has no parent")?.join(target)
    };
    ensure_not_symlink(&resolved)?;
    Ok(Some(resolved))
}

fn has_git_object_and_ref_dirs(dir: &Path) -> Result<bool> {
    let Some(meta) = crate::repo::optional(fs::symlink_metadata(dir))? else {
        return Ok(false);
    };
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing symlink at {}",
        dir.display()
    );
    if !meta.is_dir() {
        return Ok(false);
    }
    let objects = dir.join("objects");
    let Some(objects_meta) = crate::repo::optional(fs::symlink_metadata(&objects))? else {
        return Ok(false);
    };
    ensure!(
        !objects_meta.file_type().is_symlink(),
        "refusing symlink at {}",
        objects.display()
    );
    if !objects_meta.is_dir() {
        return Ok(false);
    }
    let mut has_refs = false;
    for name in ["refs", "reftable"] {
        let entry = dir.join(name);
        if let Some(entry_meta) = crate::repo::optional(fs::symlink_metadata(&entry))? {
            ensure!(
                !entry_meta.file_type().is_symlink(),
                "refusing symlink at {}",
                entry.display()
            );
            has_refs |= entry_meta.is_dir();
        }
    }
    Ok(has_refs)
}

fn is_git_dir(path: &Path) -> Result<bool> {
    let Some(meta) = crate::repo::optional(fs::symlink_metadata(path))? else {
        return Ok(false);
    };
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing symlink at {}",
        path.display()
    );
    if !meta.is_dir() {
        return Ok(false);
    }
    let head = path.join("HEAD");
    let Some(head_meta) = crate::repo::optional(fs::symlink_metadata(&head))? else {
        return Ok(false);
    };
    ensure!(
        !head_meta.file_type().is_symlink(),
        "refusing symlink at {}",
        head.display()
    );
    if !head_meta.is_file() {
        return Ok(false);
    }
    let commondir = path.join("commondir");
    if let Some(commondir_meta) = crate::repo::optional(fs::symlink_metadata(&commondir))? {
        ensure!(
            !commondir_meta.file_type().is_symlink(),
            "refusing symlink at {}",
            commondir.display()
        );
        if commondir_meta.is_file() {
            let bytes = fs::read(&commondir)?;
            let raw = bytes.trim_ascii_end();
            if !raw.is_empty() {
                let target = Path::new(OsStr::from_bytes(raw));
                let common = if target.is_absolute() {
                    target.to_path_buf()
                } else {
                    path.join(target)
                };
                ensure_not_symlink(&common)?;
                if has_git_object_and_ref_dirs(&common)? {
                    return Ok(true);
                }
            }
        }
    }
    has_git_object_and_ref_dirs(path)
}

fn local_clone_source(path: &Path) -> Result<PathBuf> {
    ensure_not_symlink(path)?;
    let Some(meta) = crate::repo::optional(fs::symlink_metadata(path))? else {
        return Ok(path.to_path_buf());
    };
    if meta.is_file() {
        if let Some(target) = gitfile_target_if_valid(path)? {
            let _ = is_git_dir(&target)?;
        }
        return Ok(path.to_path_buf());
    }
    if !meta.is_dir() {
        return Ok(path.to_path_buf());
    }
    if is_git_dir(path)? {
        return Ok(path.to_path_buf());
    }
    let candidate = path.join("gitdir");
    ensure_not_symlink(&candidate)?;
    if let Some(candidate_meta) = crate::repo::optional(fs::symlink_metadata(&candidate))? {
        if candidate_meta.is_dir() {
            if is_git_dir(&candidate)? {
                return Ok(candidate);
            }
        } else if candidate_meta.is_file()
            && let Some(target) = gitfile_target_if_valid(&candidate)?
            && is_git_dir(&target)?
        {
            return Ok(candidate);
        }
    }
    let legacy = path.join(".git");
    ensure_not_symlink(&legacy)?;
    if let Some(legacy_meta) = crate::repo::optional(fs::symlink_metadata(&legacy))? {
        if legacy_meta.is_dir() {
            let _ = is_git_dir(&legacy)?;
        } else if legacy_meta.is_file()
            && let Some(target) = gitfile_target_if_valid(&legacy)?
        {
            let _ = is_git_dir(&target)?;
        }
    }
    Ok(path.to_path_buf())
}

fn canonical_local_git_source(path: &Path) -> Result<Option<PathBuf>> {
    let source = local_clone_source(path)?;
    let Some(meta) = crate::repo::optional(fs::symlink_metadata(&source))? else {
        return Ok(None);
    };
    let mut effective = if meta.is_dir() && !is_git_dir(&source)? {
        let legacy = source.join(".git");
        ensure_not_symlink(&legacy)?;
        if crate::repo::optional(fs::symlink_metadata(&legacy))?.is_some() {
            legacy
        } else {
            source
        }
    } else {
        source
    };
    let Some(effective_meta) = crate::repo::optional(fs::symlink_metadata(&effective))? else {
        return Ok(None);
    };
    ensure_not_symlink(&effective)?;
    if effective_meta.is_file()
        && let Some(target) = gitfile_target_if_valid(&effective)?
    {
        effective = target;
        ensure_not_symlink(&effective)?;
        if crate::repo::optional(fs::symlink_metadata(&effective))?.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(effective.canonicalize()?))
}

fn clone_origins_match(repo: &Repo, existing_origin: &str, requested_url: &str) -> Result<bool> {
    if existing_origin == requested_url {
        return Ok(true);
    }
    if is_remote_url(existing_origin) || is_remote_url(requested_url) {
        return Ok(false);
    }
    let existing_resolved = resolve_overlay_clone_url(&repo.root, existing_origin)?;
    if existing_resolved == requested_url {
        return Ok(true);
    }
    let existing_canonical = canonical_local_git_source(Path::new(&existing_resolved))?;
    let requested_canonical = canonical_local_git_source(Path::new(requested_url))?;
    Ok(matches!(
        (existing_canonical, requested_canonical),
        (Some(a), Some(b)) if a == b
    ))
}

pub fn clone_overlay(
    cwd: &Path,
    url: &str,
    dir: Option<&Path>,
    base: Option<&str>,
    branch: Option<&str>,
) -> Result<i32> {
    let url = resolve_overlay_clone_url(cwd, url)?;
    let target = dir.map_or_else(|| cwd.to_owned(), |dir| cwd.join(dir));
    if let Some(base) = base {
        let base = remote_url(cwd, base)?;
        if target.join(".git").exists() {
            let existing = Repo::discover(&target)?;
            let origin = clone_origin(&existing, false)?;
            ensure!(origin == base, "existing base has a different origin");
        } else {
            git::checked(
                git::command(cwd).args(["clone", "--", &base]).arg(&target),
                None,
            )?;
        }
    }
    let repo = Repo::discover(&target)?;
    let _lock = repo.lock()?;
    repo.assert_idle()?;
    repo.assert_no_sync()?;
    repo.assert_no_pull()?;
    crate::mutation::assert_clear(&repo)?;
    ensure!(
        !repo.detached(),
        "overlay is detached; attach before cloning again"
    );
    repo.assert_no_external_worktree()?;
    if repo.overlay_dir().exists() {
        let origin = clone_origin(&repo, true)?;
        ensure!(
            clone_origins_match(&repo, &origin, &url)?,
            "existing overlay has a different origin"
        );
        if let Some(branch) = branch {
            let current = git::text(repo.overlay(["symbolic-ref", "--short", "HEAD"])?)?;
            ensure!(
                current == branch,
                "existing overlay is on branch {current}; requested {branch}"
            );
        }
        // An interrupted first clone may have an index but no materialized manifest.
        if !repo.root.join(MANIFEST).try_exists()? {
            if !repo.index_path(true)?.try_exists()? {
                configure(&repo)?;
                repo.overlay(["reset", "--mixed", "HEAD"])?;
            }
            materialize_manifest(&repo)?;
        }
        ops::reconcile(&repo, false, false)?;
        crate::say!("overlay already present in {}", repo.root.display());
        return Ok(0);
    }
    empty_overlay_directory(&repo)?;
    let protection = ops::exclude_bytes(&repo, Some(&Manifest::default()), true)?;
    repo.protect(&protection)?;
    let temp_checkout = tempfile::tempdir()?;
    let mut separate_git_dir = OsString::from("--separate-git-dir=");
    separate_git_dir.push(repo.root.join(OVERLAY_GIT_DIR));
    let mut cmd = repo.base_cmd();
    cmd.arg("clone").arg("--no-checkout").arg(separate_git_dir);
    if let Some(branch) = branch {
        cmd.args(["--branch", branch]);
    }
    git::checked(
        cmd.args(["--", &url])
            .arg(temp_checkout.path().join("checkout")),
        None,
    )?;
    drop(temp_checkout);
    install_checkout(&repo)?;
    crate::say!("cloned overlay into {}", repo.root.display());
    Ok(0)
}

fn install_checkout(repo: &Repo) -> Result<()> {
    configure(repo)?;
    repo.overlay(["reset", "--mixed", "HEAD"])?;
    materialize_manifest(repo)?;
    ops::reconcile(repo, false, false)?;
    Ok(())
}

fn materialize_manifest(repo: &Repo) -> Result<()> {
    let snapshot = repo
        .indexed(MANIFEST, true)?
        .context("overlay has no manifest in its index")?;
    let manifest = snapshot.manifest("overlay manifest")?;
    let repo = &repo.with_layout(repo.managed_files(&manifest)?.keys());
    ops::verify_index(repo, &manifest, true)?;
    atomic_write(&repo.root.join(MANIFEST), &snapshot.data)?;
    Ok(())
}

fn hook_executable() -> Result<String> {
    let executable = std::env::current_exe()?;
    Ok(shell_quote(
        executable.to_str().context("non-UTF-8 executable path")?,
    ))
}

fn managed_hook_block(content: &str) -> Option<&str> {
    let mut offset = 0;
    let mut start = None;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == HOOK_BEGIN {
            if start.is_some() {
                return None;
            }
            start = Some(offset);
        } else if trimmed == HOOK_END
            && let Some(begin) = start
        {
            return Some(&content[begin..offset + line.len()]);
        }
        offset += line.len();
    }
    None
}

fn is_stale_managed_hook(content: &str) -> bool {
    shell_hook(content)
        && managed_hook_block(content).is_some_and(|block| {
            !block.contains(OVERLAY_GIT_DIR) || block.contains(" apply >/dev/null")
        })
}

fn read_regular_hook(path: &Path) -> Result<Option<String>> {
    let Some(meta) = crate::repo::optional(fs::symlink_metadata(path))? else {
        return Ok(None);
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(None);
    }
    Ok(String::from_utf8(fs::read(path)?).ok())
}

pub fn has_stale_managed_hooks(repo: &Repo) -> Result<bool> {
    let hook_dir = repo.git_path(false, "hooks")?;
    ensure_not_symlink(&hook_dir)?;
    if !hook_dir.is_dir() {
        return Ok(false);
    }
    for name in MANAGED_HOOKS {
        if read_regular_hook(&hook_dir.join(name))?
            .is_some_and(|content| is_stale_managed_hook(&content))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn refresh_managed_hooks(repo: &Repo) -> Result<bool> {
    let hook_dir = repo.git_path(false, "hooks")?;
    ensure_not_symlink(&hook_dir)?;
    if !hook_dir.is_dir() {
        return Ok(false);
    }
    let executable = hook_executable()?;
    let mut refreshed = false;
    for name in MANAGED_HOOKS {
        let path = hook_dir.join(name);
        let Some(original) = read_regular_hook(&path)? else {
            continue;
        };
        if is_stale_managed_hook(&original)
            && update_managed_hook(&path, name, &original, &executable, true, false)?
        {
            refreshed = true;
        }
    }
    Ok(refreshed)
}

pub fn hooks(repo: &Repo, install: bool) -> Result<i32> {
    let hook_dir = repo.git_path(false, "hooks")?;
    ensure_not_symlink(&hook_dir)?;
    if install {
        fs::create_dir_all(&hook_dir)?;
    }
    let executable = hook_executable()?;
    for name in MANAGED_HOOKS {
        let path = hook_dir.join(name);
        ensure_not_symlink(&path)?;
        let original = crate::repo::optional(fs::read_to_string(&path))?.unwrap_or_default();
        update_managed_hook(&path, name, &original, &executable, install, true)?;
    }
    Ok(0)
}

fn update_managed_hook(
    path: &Path,
    name: &str,
    original: &str,
    executable: &str,
    install: bool,
    announce: bool,
) -> Result<bool> {
    let mode = fs::metadata(path).map_or(0o755, |metadata| metadata.permissions().mode() | 0o111);
    if install && !shell_hook(original) {
        if announce {
            eprintln!(
                "skipped non-shell hook {}; run overgit attach from it manually",
                path.display()
            );
        }
        return Ok(false);
    }
    let mut content = strip_hook_block(original)?;
    if install {
        let (shebang, body, generated, newline) = if content.starts_with("#!") {
            match content.find('\n') {
                Some(end) => (&content[..=end], &content[end + 1..], false, false),
                None => (content.as_str(), "", false, true),
            }
        } else {
            ("#!/bin/sh\n", content.as_str(), true, false)
        };
        let mut wrapped = shebang.to_owned();
        if newline {
            wrapped.push('\n');
        }
        writeln!(wrapped, "{HOOK_BEGIN}")?;
        if generated {
            writeln!(wrapped, "# overgit generated shebang")?;
        }
        if newline {
            writeln!(wrapped, "# overgit added shebang newline")?;
        }
        // Apply before user code so exit, exec and traps retain their normal
        // shell semantics. Keep stdin, variables and directory changes isolated.
        // A sentinel protects path newlines from command substitution trimming;
        // remove the sentinel and exactly one Git record terminator afterward.
        write!(
            wrapped,
            "(\n  if [ \"${{OVERGIT_SKIP_HOOKS:-}}\" != 1 ] && overgit_hook_root=$(git rev-parse --show-toplevel 2>/dev/null && printf .); then\n    overgit_hook_root=${{overgit_hook_root%.}}\n    overgit_hook_root=${{overgit_hook_root%?}}\n    if [ -n \"$overgit_hook_root\" ] && {{ [ -e \"$overgit_hook_root/.overgit/gitdir\" ] || [ -e \"$overgit_hook_root/.overgit/.git\" ]; }}; then\n      {executable} -C \"$overgit_hook_root\" attach >/dev/null\n    fi\n  fi\n) </dev/null || true\n{HOOK_END}\n"
        )?;
        wrapped.push_str(body);
        content = wrapped;
    }
    if content != original {
        atomic_write(path, content.as_bytes())?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        if announce {
            crate::say!("{} {}", if install { "installed" } else { "removed" }, name);
        }
        return Ok(true);
    }
    Ok(false)
}

fn shell_hook(content: &str) -> bool {
    let Some(first) = content.lines().next().filter(|line| line.starts_with("#!")) else {
        return true;
    };
    let mut words = first
        .trim_start_matches("#!")
        .split_whitespace()
        .map(|word| Path::new(word).file_name().and_then(|name| name.to_str()));
    let shell = match words.next().flatten() {
        Some("env") => words.next().flatten(),
        interpreter => interpreter,
    };
    matches!(shell, Some("sh" | "bash" | "dash" | "zsh" | "ksh"))
}

fn strip_hook_block(content: &str) -> Result<String> {
    let mut result = String::new();
    let mut inside = false;
    let mut generated_shebang = false;
    let mut added_newline = false;
    for line in content.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == HOOK_BEGIN {
            ensure!(!inside, "nested managed hook block; repair manually");
            inside = true;
        } else if line.trim_end_matches(['\r', '\n']) == HOOK_END {
            ensure!(inside, "orphan managed hook end; repair manually");
            inside = false;
        } else if inside && line.trim_end() == "# overgit generated shebang" {
            generated_shebang = true;
        } else if inside && line.trim_end() == "# overgit added shebang newline" {
            added_newline = true;
        } else if !inside {
            result.push_str(line);
        }
    }
    ensure!(!inside, "unterminated managed hook block; repair manually");
    if generated_shebang {
        ensure!(
            result.starts_with("#!/bin/sh\n"),
            "managed hook shebang changed; repair manually"
        );
        result.drain(.."#!/bin/sh\n".len());
    }
    if added_newline
        && result
            .strip_suffix('\n')
            .is_some_and(|line| !line.contains('\n'))
    {
        result.pop();
    }
    Ok(result)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn worktree_add(
    repo: &Repo,
    path: &Path,
    commit: Option<&str>,
    branch: Option<&str>,
    overlay_branch: Option<&str>,
) -> Result<i32> {
    repo.require_mounted()?;
    repo.overlay(["rev-parse", "--verify", "HEAD"])?;
    let target = repo.cwd.join(path);
    let mut base = repo.base_cmd();
    base.args(["worktree", "add"]);
    if let Some(branch) = branch {
        base.args(["-b", branch]);
    }
    git::checked(base.arg("--").arg(&target).args(commit), None)?;
    let child = Repo::discover(&target)?;
    let selected_branch = if let Some(branch) = overlay_branch.or(branch) {
        branch.to_owned()
    } else {
        match child.branch(false, true)? {
            Some(name) => name,
            None => child
                .root
                .file_name()
                .context("worktree has no directory name")?
                .to_str()
                .context("non-UTF-8 worktree name")?
                .to_owned(),
        }
    };
    configure(repo)?;
    let exists = git::output(
        repo.overlay_cmd().args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{selected_branch}"),
        ]),
        None,
    )?;
    ensure!(
        exists.status.success() || exists.status.code() == Some(1),
        "cannot inspect overlay branch"
    );
    let mut overlay = repo.overlay_cmd();
    overlay.args(["worktree", "add", "--no-checkout"]);
    let from = if exists.status.success() {
        &selected_branch
    } else {
        overlay.args(["-b", &selected_branch]);
        "HEAD"
    };
    git::checked(overlay.arg("--").arg(child.root.join(".overgit")).arg(from), None).with_context(|| format!("base worktree {} exists, but linking its overlay failed; remove that worktree or retry with a different --overlay-branch", child.root.display()))?;
    relocate_worktree_gitfile(&child)?;
    install_checkout(&child)?;
    crate::say!(
        "created worktree {} with overlay branch {selected_branch}",
        child.root.display()
    );
    Ok(0)
}

fn relocate_worktree_gitfile(child: &Repo) -> Result<()> {
    let legacy_gitfile = child.root.join(LEGACY_OVERLAY_GIT_DIR);
    let preferred_gitfile = child.root.join(OVERLAY_GIT_DIR);
    let worktree_git_dir = read_gitfile_target(&legacy_gitfile)?;
    ensure!(
        !preferred_gitfile.try_exists()?,
        "conflicting {} already exists",
        preferred_gitfile.display()
    );
    ensure_not_symlink(&worktree_git_dir)?;
    fs::rename(&legacy_gitfile, &preferred_gitfile)?;
    let mut admin_gitdir = preferred_gitfile.as_os_str().as_bytes().to_vec();
    admin_gitdir.push(b'\n');
    atomic_write(&worktree_git_dir.join("gitdir"), &admin_gitdir)?;
    Ok(())
}

pub fn worktree_list(repo: &Repo) -> Result<i32> {
    for root in ops::worktree_roots(repo)? {
        if !root.exists() {
            continue;
        }
        let child = match Repo::discover(&root) {
            Ok(child) => child,
            Err(error) => {
                crate::say!("{}\tunavailable\t{}", root.display(), error);
                continue;
            }
        };
        let branch =
            symbolic_branch(&child, false).unwrap_or_else(|error| format!("unavailable ({error})"));
        let overlay = if child.overlay_dir().exists() {
            let overlay_branch = symbolic_branch(&child, true)
                .unwrap_or_else(|error| format!("unavailable ({error})"));
            let owned = child.manifest().map_or_else(
                |_| "invalid manifest".into(),
                |manifest| {
                    let count = manifest.entries.len();
                    let noun = if count == 1 { "path" } else { "paths" };
                    format!("{count} {noun}")
                },
            );
            format!(
                "overlay {overlay_branch}, {owned}{}",
                if child.detached() { ", detached" } else { "" }
            )
        } else {
            "no overlay".into()
        };
        crate::say!(
            "{}\t{branch}\t{overlay}{}",
            root.display(),
            if root == repo.root { "\tcurrent" } else { "" }
        );
    }
    Ok(0)
}

fn symbolic_branch(repo: &Repo, overlay: bool) -> Result<String> {
    Ok(repo
        .branch(overlay, true)?
        .unwrap_or_else(|| "(detached HEAD)".into()))
}

pub fn worktree_remove(repo: &Repo, path: &Path, force: bool) -> Result<i32> {
    let target = repo.cwd.join(path).canonicalize()?;
    ensure!(target != repo.root, "cannot remove the current worktree");
    let roots = ops::worktree_roots(repo)?;
    ensure!(
        roots
            .iter()
            .skip(1)
            .any(|root| root.canonicalize().is_ok_and(|root| root == target)),
        "target is not a linked worktree of this base"
    );
    let child = Repo::discover(&target)?;
    if !force {
        crate::mutation::assert_clear(&child)?;
        let pull = child.local("pull.json");
        let pull_install = child.local("pull-install.json");
        ensure_not_symlink(&pull)?;
        ensure_not_symlink(&pull_install)?;
        ensure!(
            !pull.try_exists()? && !pull_install.try_exists()?,
            "target has a pending pull; continue or abort it before removal, or use --force"
        );
    }
    if child.overlay_dir().exists() {
        let common = child.overlay_common()?;
        let caller_common = repo.overlay_common()?;
        ensure!(
            common == caller_common,
            "target has an independent overlay; refusing to delete its repository"
        );
        if !force {
            child.assert_no_sync()?;
            let dirty = if child.detached() {
                child.overlay(["diff", "--cached", "--name-only", "-z"])?
            } else {
                child.overlay(["status", "--porcelain=v1", "-z", "--untracked-files=no"])?
            };
            ensure!(
                dirty.is_empty(),
                "target overlay has uncommitted changes; commit them or use --force"
            );
        }
    }
    let mut cmd = repo.base_cmd();
    cmd.args(["worktree", "remove"])
        .args(force.then_some("--force"));
    git::checked(cmd.arg("--").arg(&target), None)?;
    repo.invalidate_base();
    repo.overlay(["worktree", "prune"])?;
    ops::excludes(repo)?;
    crate::say!(
        "removed worktree {}; branches were retained",
        target.display()
    );
    Ok(0)
}
