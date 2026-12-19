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
    ffi::OsString,
    fmt::Write as _,
    fs,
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
    repo.overlay(["config", "core.bare", "false"])?;
    repo.overlay(["config", "extensions.worktreeConfig", "true"])?;
    let worktree = if repo.overlay_dir().is_file() {
        root
    } else {
        "../.."
    };
    repo.overlay(["config", "--worktree", "core.worktree", worktree])?;
    // core.worktree is per checkout, never shared with linked overlay worktrees.
    let result = git::output(
        repo.overlay_cmd()
            .args(["config", "--local", "--unset-all", "core.worktree"]),
        None,
    )?;
    ensure!(
        result.status.success() || result.status.code() == Some(5),
        "cannot remove shared overlay core.worktree"
    );
    repo.overlay(["config", "status.showUntrackedFiles", "no"])?;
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

fn remote_url(cwd: &Path, url: &str) -> Result<String> {
    ensure!(!url.is_empty(), "remote URL must not be empty");
    if url.contains(':') || Path::new(url).is_absolute() {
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

pub fn clone_overlay(
    cwd: &Path,
    url: &str,
    dir: Option<&Path>,
    base: Option<&str>,
    branch: Option<&str>,
) -> Result<i32> {
    let url = remote_url(cwd, url)?;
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
    crate::mutation::assert_clear(&repo)?;
    ensure!(
        !repo.detached(),
        "overlay is detached; attach before cloning again"
    );
    repo.assert_no_external_worktree()?;
    if repo.overlay_dir().exists() {
        let origin = clone_origin(&repo, true)?;
        ensure!(origin == url, "existing overlay has a different origin");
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
                |manifest| format!("{} paths", manifest.entries.len()),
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
        let pull = child.local("pull");
        ensure_not_symlink(&pull)?;
        ensure!(
            !pull.try_exists()?,
            "target has a pending pull; complete it or preserve its isolated work before removal"
        );
        let backups = child.local("backups");
        ensure_not_symlink(&backups)?;
        ensure!(
            !backups.try_exists()? || fs::read_dir(&backups)?.next().transpose()?.is_none(),
            "target has recovery backups; move them outside the worktree before removal or use --force to discard them"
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
    repo.overlay(["worktree", "prune"])?;
    ops::excludes(repo)?;
    crate::say!(
        "removed worktree {}; branches were retained",
        target.display()
    );
    Ok(0)
}
