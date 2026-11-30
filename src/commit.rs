use crate::{git, mutation, ops, repo::Repo};
use anyhow::{Context as _, Result};
use std::{
    collections::BTreeSet,
    env,
    ffi::OsStr,
    fs,
    io::{Read as _, Seek as _, Write as _},
    os::unix::{
        fs::{PermissionsExt as _, symlink},
        process::CommandExt as _,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::Ordering,
};

const HOOK: &str = "reference-transaction";
const ORIGINAL: &str = "OVERGIT_COMMIT_ORIGINAL_HOOKS";
const ROOT: &str = "OVERGIT_COMMIT_WORKTREE";
const BRIDGE: &str = "OVERGIT_COMMIT_HOOK_BRIDGE";
const CALLER_CONFIG: &str = "OVERGIT_COMMIT_CALLER_CONFIG";

pub fn run(repo: &Repo, message: Option<&str>, amend: bool, no_all: bool) -> Result<i32> {
    repo.require_mounted()?;
    if !no_all {
        mutation::run(repo, &[], || ops::stage_owned(repo))?;
    }
    with_hooks(repo, repo.interactive_cmd(), |mut git| {
        if let Some(message) = message {
            git.args(["-m", message]);
        }
        if amend {
            git.arg("--amend");
        }
        if crate::QUIET.load(Ordering::Relaxed) {
            git.arg("--quiet");
        }
        Ok(git.status()?.code().unwrap_or(1))
    })
}

pub fn initialize(repo: &Repo) -> Result<()> {
    with_hooks(repo, repo.overlay_cmd(), |mut git| {
        git::checked(git.args(["-m", "overgit: initialise overlay"]), None).map(drop)
    })
}

fn with_hooks<T>(
    repo: &Repo,
    mut git: Command,
    invoke: impl FnOnce(Command) -> Result<T>,
) -> Result<T> {
    let tree = git::text(repo.overlay(["write-tree"])?)?;
    ops::validate_commit_tree(repo, &tree)?;
    // Let Git own the real index, including edits staged by a rejecting hook.
    // Its prepared reference transaction supplies the final immutable commit.
    let original = repo.git_path(true, "hooks")?;
    let hooks = tempfile::tempdir()?;
    let executable = env::current_exe()?;
    if original.is_dir() {
        for item in fs::read_dir(&original)? {
            let item = item?;
            if item.file_name() != HOOK && is_executable(&item.path()) {
                symlink(&executable, hooks.path().join(item.file_name()))?;
            }
        }
    }
    symlink(executable, hooks.path().join(HOOK))?;
    if let Some(value) = env::var_os("GIT_CONFIG_PARAMETERS") {
        git.env(CALLER_CONFIG, value);
    } else {
        git.env_remove(CALLER_CONFIG);
    }
    git.env(ORIGINAL, &original)
        .env(ROOT, &repo.root)
        .env(BRIDGE, hooks.path())
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks.path().display()))
        .arg("commit");
    invoke(git)
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

pub fn hook_invocation() -> Option<Result<i32>> {
    let original = env::var_os(ORIGINAL)?;
    let mut args = env::args_os();
    let invocation = PathBuf::from(args.next()?);
    if invocation.parent()? != Path::new(&env::var_os(BRIDGE)?) {
        return None;
    }
    let name = invocation.file_name()?;
    let path = PathBuf::from(original).join(name);
    let mut user_hook = Command::new(&path);
    user_hook
        .env_remove(BRIDGE)
        .env_remove(ORIGINAL)
        .env_remove(ROOT)
        .env_remove(CALLER_CONFIG);
    if let Some(config) = env::var_os(CALLER_CONFIG) {
        user_hook.env("GIT_CONFIG_PARAMETERS", config);
    } else {
        user_hook.env_remove("GIT_CONFIG_PARAMETERS");
    }
    if name == HOOK {
        Some(reference_hook(&path, user_hook, &args.next()?))
    } else {
        Some(Err(user_hook.args(args).exec().into()))
    }
}

fn reference_hook(original: &Path, mut user_hook: Command, phase: &OsStr) -> Result<i32> {
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    if phase == "prepared" {
        let root = env::var_os(ROOT).context("commit worktree missing")?;
        let repo = Repo::discover(Path::new(&root))?;
        // A user hook can run Git in another repository.
        let actual = git::text(git::checked(
            Command::new("git").args(["rev-parse", "--absolute-git-dir"]),
            None,
        )?)?;
        if Path::new(&actual)
            == Path::new(&git::text(
                repo.overlay(["rev-parse", "--absolute-git-dir"])?,
            )?)
        {
            let branch = repo.overlay_head_ref()?;
            let mut commits = BTreeSet::new();
            for record in input.split(|c| *c == b'\n').filter(|r| !r.is_empty()) {
                let mut fields = record.splitn(3, |c| *c == b' ');
                let (_, new, name) = (fields.next(), fields.next(), fields.next());
                let new = new.context("missing new reference value")?;
                let name = name.context("missing reference name")?;
                if (name == b"HEAD" || name == branch.as_bytes())
                    && new.iter().all(u8::is_ascii_hexdigit)
                    && new.iter().any(|b| *b != b'0')
                {
                    commits.insert(str::from_utf8(new)?);
                }
            }
            for commit in commits {
                ops::validate_commit_tree(&repo, commit)?;
            }
        }
    }
    if !is_executable(original) {
        return Ok(0);
    }
    let mut records = tempfile::tempfile()?;
    records.write_all(&input)?;
    records.rewind()?;
    Ok(user_hook
        .arg(phase)
        .stdin(records)
        .status()?
        .code()
        .unwrap_or(1))
}
