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
    let common = match crate::repo::optional(fs::symlink_metadata(git_dir.join("commondir"))) {
        Ok(None) => git_dir.to_path_buf(),
        Ok(Some(meta)) if meta.is_file() => {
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
        Ok(Some(_)) | Err(_) => return true,
    };
    for dir in [&common, git_dir] {
        if !matches!(
            crate::repo::optional(fs::symlink_metadata(dir.join("reftable"))),
            Ok(None)
        ) {
            return true;
        }
    }
    let replace_dir = common.join("refs/replace");
    match crate::repo::optional(fs::symlink_metadata(&replace_dir)) {
        Ok(None) => {}
        Ok(Some(meta)) if meta.is_dir() => {
            let Ok(mut entries) = fs::read_dir(&replace_dir) else {
                return true;
            };
            if entries.next().is_some() {
                return true;
            }
        }
        Ok(Some(_)) | Err(_) => return true,
    }
    let packed_refs = common.join("packed-refs");
    match crate::repo::optional(fs::symlink_metadata(&packed_refs)) {
        Ok(None) => {}
        Ok(Some(meta)) if meta.is_file() => {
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
        Ok(Some(_)) | Err(_) => return true,
    }
    false
}

fn validated_tree_matches(non_zero_oids: &BTreeSet<&str>) -> bool {
    validated_tree_matches_with(
        non_zero_oids,
        env::var_os("GIT_REPLACE_REF_BASE").as_deref(),
        env::var_os("GIT_DIR").as_deref(),
        env::var_os(EXPECTED_GIT_DIR).as_deref(),
        env::var_os(VALIDATED_TREE).as_deref(),
    )
}

fn validated_tree_matches_with(
    non_zero_oids: &BTreeSet<&str>,
    replace_ref_base: Option<&OsStr>,
    git_dir: Option<&OsStr>,
    expected_dir: Option<&OsStr>,
    validated_tree: Option<&OsStr>,
) -> bool {
    if replace_ref_base.is_some() {
        return false;
    }
    let (Some(git_dir), Some(expected_dir), Some(validated_tree)) =
        (git_dir, expected_dir, validated_tree)
    else {
        return false;
    };
    let Some(validated_tree) = validated_tree.to_str() else {
        return false;
    };
    if !crate::repo::is_valid_oid(validated_tree.as_bytes()) {
        return false;
    }
    let (Ok(actual_canon), Ok(expected_canon)) = (
        Path::new(git_dir).canonicalize(),
        Path::new(expected_dir).canonicalize(),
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
    cmd.arg("--git-dir")
        .arg(git_dir)
        .args(["rev-parse", "--revs-only", "--end-of-options"]);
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

fn fallback_commit_oids<'a>(input: &'a [u8], branch: &str) -> Result<BTreeSet<&'a str>> {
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
    Ok(commits)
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
                for commit in fallback_commit_oids(&input, &branch)? {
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

#[cfg(test)]
mod tests {
    use super::{
        collect_non_zero_new_oids, common_dir_may_have_replace_refs, fallback_commit_oids,
        is_executable, validated_tree_matches_with,
    };
    use crate::git;
    use anyhow::Result;
    use std::{
        collections::BTreeSet,
        ffi::OsStr,
        fs,
        os::unix::fs::{PermissionsExt as _, symlink},
    };

    #[test]
    fn is_executable_requires_regular_file_with_execute_bit() -> Result<()> {
        let dir = tempfile::tempdir()?;

        let mode_755 = dir.path().join("exec-755");
        fs::write(&mode_755, b"#!/bin/sh\n")?;
        fs::set_permissions(&mode_755, fs::Permissions::from_mode(0o755))?;
        assert!(is_executable(&mode_755));

        let mode_111 = dir.path().join("exec-111");
        fs::write(&mode_111, b"")?;
        fs::set_permissions(&mode_111, fs::Permissions::from_mode(0o111))?;
        assert!(is_executable(&mode_111));

        let mode_644 = dir.path().join("non-exec-644");
        fs::write(&mode_644, b"#!/bin/sh\n")?;
        fs::set_permissions(&mode_644, fs::Permissions::from_mode(0o644))?;
        assert!(!is_executable(&mode_644));

        let exec_dir = dir.path().join("exec-dir");
        fs::create_dir(&exec_dir)?;
        fs::set_permissions(&exec_dir, fs::Permissions::from_mode(0o755))?;
        assert!(!is_executable(&exec_dir));

        assert!(!is_executable(&dir.path().join("missing")));
        Ok(())
    }

    #[test]
    fn collect_non_zero_new_oids_filters_deletions_non_hex_and_malformed_lines() {
        assert_eq!(collect_non_zero_new_oids(b""), Some(BTreeSet::new()));
        assert_eq!(collect_non_zero_new_oids(b"\n\n"), Some(BTreeSet::new()));
        assert_eq!(collect_non_zero_new_oids(b"malformed line\n"), None);
        assert_eq!(collect_non_zero_new_oids(b"only-two fields\n"), None);

        let zero = "0".repeat(40);
        let all_ones = "1".repeat(40);
        let other = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";

        let deletion = format!("{all_ones} {zero} refs/heads/main\n");
        assert_eq!(
            collect_non_zero_new_oids(deletion.as_bytes()),
            Some(BTreeSet::new())
        );

        let symbolic = format!("{zero} ref:refs/heads/main HEAD\n");
        assert_eq!(
            collect_non_zero_new_oids(symbolic.as_bytes()),
            Some(BTreeSet::new())
        );

        let mixed = format!(
            "\n{zero} {all_ones} HEAD\n{all_ones} {zero} refs/heads/old\n{zero} {other} refs/heads/main\n{zero} {all_ones} refs/tags/v1\n"
        );
        assert_eq!(
            collect_non_zero_new_oids(mixed.as_bytes()),
            Some(BTreeSet::from([all_ones.as_str(), other]))
        );
    }

    #[test]
    fn common_dir_may_have_replace_refs_checks_commondir_reftable_loose_and_packed() -> Result<()> {
        let dir = tempfile::tempdir()?;

        // Clean main gitdir -> false.
        let main_git = dir.path().join("main-git");
        fs::create_dir_all(main_git.join("refs/heads"))?;
        assert!(!common_dir_may_have_replace_refs(&main_git));

        // Linked gitdir with relative and absolute commondir -> false.
        let linked_rel = main_git.join("worktrees/rel");
        fs::create_dir_all(&linked_rel)?;
        fs::write(linked_rel.join("commondir"), b"../..\n")?;
        assert!(!common_dir_may_have_replace_refs(&linked_rel));

        let linked_abs = dir.path().join("linked-abs");
        fs::create_dir_all(&linked_abs)?;
        fs::write(
            linked_abs.join("commondir"),
            format!("{}\r\n", main_git.display()),
        )?;
        assert!(!common_dir_may_have_replace_refs(&linked_abs));

        // Non-NotFound error on commondir (git_dir is a regular file -> NotADirectory) -> true.
        let file_git = dir.path().join("file-git");
        fs::write(&file_git, b"not a dir\n")?;
        assert!(common_dir_may_have_replace_refs(&file_git));

        // Symlinked, directory, and empty commondir -> true.
        let bad_sym = dir.path().join("bad-sym");
        fs::create_dir(&bad_sym)?;
        symlink(linked_rel.join("commondir"), bad_sym.join("commondir"))?;
        assert!(common_dir_may_have_replace_refs(&bad_sym));

        let bad_dir = dir.path().join("bad-dir");
        fs::create_dir_all(bad_dir.join("commondir"))?;
        assert!(common_dir_may_have_replace_refs(&bad_dir));

        let bad_empty = dir.path().join("bad-empty");
        fs::create_dir(&bad_empty)?;
        fs::write(bad_empty.join("commondir"), b"\n")?;
        assert!(common_dir_may_have_replace_refs(&bad_empty));

        // reftable in common, in git_dir, or non-NotFound error on common/reftable -> true.
        fs::create_dir(main_git.join("reftable"))?;
        assert!(common_dir_may_have_replace_refs(&linked_rel));
        fs::remove_dir(main_git.join("reftable"))?;

        fs::create_dir(linked_rel.join("reftable"))?;
        assert!(common_dir_may_have_replace_refs(&linked_rel));
        fs::remove_dir(linked_rel.join("reftable"))?;

        let bad_common_target = dir.path().join("bad-common-target");
        fs::create_dir(&bad_common_target)?;
        fs::write(
            bad_common_target.join("commondir"),
            format!("{}\n", file_git.display()),
        )?;
        assert!(common_dir_may_have_replace_refs(&bad_common_target));

        // Empty refs/replace dir -> false; non-empty -> true.
        fs::create_dir_all(main_git.join("refs/replace"))?;
        assert!(!common_dir_may_have_replace_refs(&main_git));
        fs::write(main_git.join("refs/replace/abc"), b"def\n")?;
        assert!(common_dir_may_have_replace_refs(&main_git));
        fs::remove_dir_all(main_git.join("refs/replace"))?;

        // Symlinked refs/replace, regular file refs/replace, and non-dir refs/ -> true.
        let outside_replace = dir.path().join("outside-replace");
        fs::create_dir(&outside_replace)?;
        symlink(&outside_replace, main_git.join("refs/replace"))?;
        assert!(common_dir_may_have_replace_refs(&main_git));
        fs::remove_file(main_git.join("refs/replace"))?;

        fs::write(main_git.join("refs/replace"), b"file\n")?;
        assert!(common_dir_may_have_replace_refs(&main_git));
        fs::remove_file(main_git.join("refs/replace"))?;

        let file_refs_git = dir.path().join("file-refs-git");
        fs::create_dir(&file_refs_git)?;
        fs::write(file_refs_git.join("refs"), b"not a dir\n")?;
        assert!(common_dir_may_have_replace_refs(&file_refs_git));

        // packed-refs without refs/replace/ -> false; with refs/replace/ -> true.
        fs::write(
            main_git.join("packed-refs"),
            b"# pack-refs\n1111111111111111111111111111111111111111 refs/heads/main\n",
        )?;
        assert!(!common_dir_may_have_replace_refs(&main_git));

        fs::write(
            main_git.join("packed-refs"),
            b"# pack-refs\n1111111111111111111111111111111111111111 refs/replace/2222222222222222222222222222222222222222\n",
        )?;
        assert!(common_dir_may_have_replace_refs(&main_git));
        fs::remove_file(main_git.join("packed-refs"))?;

        // Symlinked packed-refs and directory packed-refs -> true.
        let outside_packed = dir.path().join("outside-packed");
        fs::write(&outside_packed, b"# pack-refs\n")?;
        symlink(&outside_packed, main_git.join("packed-refs"))?;
        assert!(common_dir_may_have_replace_refs(&main_git));
        fs::remove_file(main_git.join("packed-refs"))?;

        fs::create_dir(main_git.join("packed-refs"))?;
        assert!(common_dir_may_have_replace_refs(&main_git));
        fs::remove_dir(main_git.join("packed-refs"))?;

        Ok(())
    }

    #[test]
    fn validated_tree_matches_with_checks_env_dirs_replace_refs_and_multiple_oids() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("repo");
        fs::create_dir(&root)?;
        git::run(&root, ["init", "-b", "main"])?;
        git::run(&root, ["config", "user.name", "Test"])?;
        git::run(&root, ["config", "user.email", "test@example.com"])?;
        fs::write(root.join("file.txt"), b"v1\n")?;
        git::run(&root, ["add", "file.txt"])?;
        git::run(&root, ["commit", "-m", "first"])?;
        let commit1 = git::text(git::run(&root, ["rev-parse", "HEAD"])?)?;
        let tree1 = git::text(git::run(&root, ["rev-parse", "HEAD^{tree}"])?)?;

        // Second commit with identical tree so multi-OID fast path can be exercised.
        git::run(&root, ["commit", "--allow-empty", "-m", "same-tree"])?;
        let commit2 = git::text(git::run(&root, ["rev-parse", "HEAD"])?)?;

        // Third commit with a different tree.
        fs::write(root.join("file.txt"), b"v2\n")?;
        git::run(&root, ["add", "file.txt"])?;
        git::run(&root, ["commit", "-m", "different-tree"])?;
        let commit3 = git::text(git::run(&root, ["rev-parse", "HEAD"])?)?;
        let tree3 = git::text(git::run(&root, ["rev-parse", "HEAD^{tree}"])?)?;
        assert_ne!(tree1, tree3);

        let git_dir = root.join(".git");
        let other_dir = dir.path().join("other");
        fs::create_dir(&other_dir)?;

        let one = BTreeSet::from([commit1.as_str()]);
        let two_same = BTreeSet::from([commit1.as_str(), commit2.as_str()]);
        let two_mixed = BTreeSet::from([commit1.as_str(), commit3.as_str()]);
        let missing = "f".repeat(40);
        let nonexistent = BTreeSet::from([missing.as_str()]);

        // Single matching OID -> true.
        assert!(validated_tree_matches_with(
            &one,
            None,
            Some(git_dir.as_os_str()),
            Some(git_dir.as_os_str()),
            Some(OsStr::new(&tree1)),
        ));

        // Single mismatching OID -> false.
        assert!(!validated_tree_matches_with(
            &one,
            None,
            Some(git_dir.as_os_str()),
            Some(git_dir.as_os_str()),
            Some(OsStr::new(&tree3)),
        ));

        // Multiple matching OIDs -> true (omits --verify).
        assert!(validated_tree_matches_with(
            &two_same,
            None,
            Some(git_dir.as_os_str()),
            Some(git_dir.as_os_str()),
            Some(OsStr::new(&tree1)),
        ));

        // Multiple OIDs where one mismatches -> false.
        assert!(!validated_tree_matches_with(
            &two_mixed,
            None,
            Some(git_dir.as_os_str()),
            Some(git_dir.as_os_str()),
            Some(OsStr::new(&tree1)),
        ));

        // Non-existent OID -> git rev-parse fails -> false.
        assert!(!validated_tree_matches_with(
            &nonexistent,
            None,
            Some(git_dir.as_os_str()),
            Some(git_dir.as_os_str()),
            Some(OsStr::new(&tree1)),
        ));

        // Invalid VALIDATED_TREE -> false.
        assert!(!validated_tree_matches_with(
            &one,
            None,
            Some(git_dir.as_os_str()),
            Some(git_dir.as_os_str()),
            Some(OsStr::new("not-a-valid-oid")),
        ));

        // Mismatched GIT_DIR vs EXPECTED_GIT_DIR -> false.
        assert!(!validated_tree_matches_with(
            &one,
            None,
            Some(git_dir.as_os_str()),
            Some(other_dir.as_os_str()),
            Some(OsStr::new(&tree1)),
        ));

        // GIT_REPLACE_REF_BASE set -> false.
        assert!(!validated_tree_matches_with(
            &one,
            Some(OsStr::new("refs/custom-replace/")),
            Some(git_dir.as_os_str()),
            Some(git_dir.as_os_str()),
            Some(OsStr::new(&tree1)),
        ));

        // Missing required arguments -> false.
        assert!(!validated_tree_matches_with(
            &one,
            None,
            None,
            Some(git_dir.as_os_str()),
            Some(OsStr::new(&tree1)),
        ));

        // Replace ref present in repository -> false.
        git::run(&root, ["replace", &commit1, &commit3])?;
        assert!(!validated_tree_matches_with(
            &one,
            None,
            Some(git_dir.as_os_str()),
            Some(git_dir.as_os_str()),
            Some(OsStr::new(&tree1)),
        ));
        Ok(())
    }

    #[test]
    fn fallback_commit_oids_selects_only_head_and_branch_non_zero_hex_oids() -> Result<()> {
        let zero = "0".repeat(40);
        let head_oid = "1".repeat(40);
        let branch_oid = "2".repeat(40);
        let tag_oid = "3".repeat(40);

        let input = format!(
            "\n{zero} {head_oid} HEAD\n{zero} {branch_oid} refs/heads/main\n{zero} {tag_oid} refs/tags/v1\n{head_oid} {zero} HEAD\n{branch_oid} {zero} refs/heads/main\n{zero} ref:refs/heads/main HEAD\n"
        );
        assert_eq!(
            fallback_commit_oids(input.as_bytes(), "refs/heads/main")?,
            BTreeSet::from([head_oid.as_str(), branch_oid.as_str()])
        );

        let only_unrelated = format!("{zero} {tag_oid} refs/tags/v1\n");
        assert!(fallback_commit_oids(only_unrelated.as_bytes(), "refs/heads/main")?.is_empty());

        let only_head = format!("{zero} {head_oid} HEAD\n");
        assert_eq!(
            fallback_commit_oids(only_head.as_bytes(), "refs/heads/main")?,
            BTreeSet::from([head_oid.as_str()])
        );

        let only_branch = format!("{zero} {branch_oid} refs/heads/main\n");
        assert_eq!(
            fallback_commit_oids(only_branch.as_bytes(), "refs/heads/main")?,
            BTreeSet::from([branch_oid.as_str()])
        );

        assert!(fallback_commit_oids(b"malformed\n", "refs/heads/main").is_err());
        assert!(fallback_commit_oids(b"old-only new-only\n", "refs/heads/main").is_err());
        Ok(())
    }
}
