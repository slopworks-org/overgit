use crate::{git, mutation, ops, repo::Repo};
use anyhow::{Context as _, Result};
use std::{
    collections::BTreeSet,
    env,
    ffi::OsStr,
    fs,
    io::{Read as _, Seek as _, Write as _},
    os::unix::{
        ffi::OsStrExt as _,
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
const VALIDATED_TREE: &str = "OVERGIT_VALIDATED_TREE";
const EXPECTED_GIT_DIR: &str = "OVERGIT_EXPECTED_GIT_DIR";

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
    let expected_git_dir = repo.overlay_git_dir()?.canonicalize()?;
    if let Some(value) = env::var_os("GIT_CONFIG_PARAMETERS") {
        git.env(CALLER_CONFIG, value);
    } else {
        git.env_remove(CALLER_CONFIG);
    }
    git.env(ORIGINAL, &original)
        .env(ROOT, &repo.root)
        .env(BRIDGE, hooks.path())
        .env(VALIDATED_TREE, &tree)
        .env(EXPECTED_GIT_DIR, &expected_git_dir)
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks.path().display()))
        .arg("commit");
    repo.invalidate_all();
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
        .env_remove(CALLER_CONFIG)
        .env_remove(VALIDATED_TREE)
        .env_remove(EXPECTED_GIT_DIR);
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

fn collect_non_zero_new_oids(input: &[u8]) -> Option<BTreeSet<&str>> {
    let mut oids = BTreeSet::new();
    for record in input.split(|c| *c == b'\n').filter(|r| !r.is_empty()) {
        let mut fields = record.splitn(3, |c| *c == b' ');
        let (_, Some(new), Some(_name)) = (fields.next(), fields.next(), fields.next()) else {
            return None;
        };
        if new.iter().all(u8::is_ascii_hexdigit) && new.iter().any(|b| *b != b'0') {
            oids.insert(std::str::from_utf8(new).ok()?);
        }
    }
    Some(oids)
}

fn common_dir_may_have_replace_refs(git_dir: &Path) -> bool {
    let common = match fs::symlink_metadata(git_dir.join("commondir")) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => git_dir.to_path_buf(),
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            let Ok(bytes) = fs::read(git_dir.join("commondir")) else {
                return true;
            };
            let raw = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            if raw.is_empty() {
                return true;
            }
            let target = Path::new(OsStr::from_bytes(raw));
            if target.is_absolute() {
                target.to_path_buf()
            } else {
                git_dir.join(target)
            }
        }
        Err(_) | Ok(_) => return true,
    };
    for dir in [&common, git_dir] {
        match fs::symlink_metadata(dir.join("reftable")) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            _ => return true,
        }
    }
    let replace_dir = common.join("refs/replace");
    match fs::symlink_metadata(&replace_dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            let Ok(mut entries) = fs::read_dir(&replace_dir) else {
                return true;
            };
            if entries.next().is_some() {
                return true;
            }
        }
        _ => return true,
    }
    let packed_refs = common.join("packed-refs");
    match fs::symlink_metadata(&packed_refs) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            let Ok(bytes) = fs::read(&packed_refs) else {
                return true;
            };
            if bytes
                .windows(b"refs/replace/".len())
                .any(|w| w == b"refs/replace/")
            {
                return true;
            }
        }
        _ => return true,
    }
    false
}

fn validated_tree_matches(non_zero_oids: &BTreeSet<&str>) -> bool {
    if env::var_os("GIT_REPLACE_REF_BASE").is_some() {
        return false;
    }
    let (Some(git_dir), Some(expected_dir), Some(validated_tree)) = (
        env::var_os("GIT_DIR"),
        env::var_os(EXPECTED_GIT_DIR),
        env::var_os(VALIDATED_TREE),
    ) else {
        return false;
    };
    let Some(validated_tree) = validated_tree.to_str() else {
        return false;
    };
    if !crate::repo::is_valid_oid(validated_tree.as_bytes()) {
        return false;
    }
    let (Ok(actual_canon), Ok(expected_canon)) = (
        Path::new(&git_dir).canonicalize(),
        Path::new(&expected_dir).canonicalize(),
    ) else {
        return false;
    };
    if actual_canon != expected_canon {
        return false;
    }
    if common_dir_may_have_replace_refs(&actual_canon) {
        return false;
    }
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir").arg(&git_dir).arg("rev-parse");
    if non_zero_oids.len() == 1 {
        cmd.arg("--verify");
    }
    cmd.arg("--end-of-options");
    for oid in non_zero_oids {
        cmd.arg(format!("{oid}^{{tree}}"));
    }
    let Ok(output) = git::output(&mut cmd, None) else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let Ok(text) = std::str::from_utf8(&output.stdout) else {
        return false;
    };
    let lines: Vec<&str> = text.lines().collect();
    lines.len() == non_zero_oids.len() && lines.into_iter().all(|line| line == validated_tree)
}

fn reference_hook(original: &Path, mut user_hook: Command, phase: &OsStr) -> Result<i32> {
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    if phase == "prepared" {
        let fast_oids = collect_non_zero_new_oids(&input);
        let skip_full_validation = match &fast_oids {
            Some(oids) if oids.is_empty() => true,
            Some(oids) => validated_tree_matches(oids),
            None => false,
        };
        if !skip_full_validation {
            let root = env::var_os(ROOT).context("commit worktree missing")?;
            let repo = Repo::discover(Path::new(&root))?;
            // A user hook can run Git in another repository.
            let actual = git::text(git::checked(
                Command::new("git").args(["rev-parse", "--absolute-git-dir"]),
                None,
            )?)?;
            if Path::new(&actual).canonicalize()? == repo.overlay_git_dir()?.canonicalize()? {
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
