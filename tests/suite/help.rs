use crate::support;
use std::process::Command;
use support::OutputExt as _;

#[test]
fn every_command_help_works_without_git_or_a_repository() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    for command in [
        "",
        "init",
        "clone",
        "add",
        "rm",
        "untrack",
        "list",
        "which",
        "status",
        "commit",
        "diff",
        "log",
        "push",
        "fetch",
        "pull",
        "git",
        "base",
        "attach",
        "detach",
        "sync",
        "resolve",
        "doctor",
        "hooks",
        "hooks install",
        "hooks uninstall",
        "worktree",
        "worktree add",
        "worktree list",
        "worktree remove",
        "worktree prune",
        "update",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_overgit"))
            .current_dir(temp.path())
            .env_clear()
            .env("PATH", temp.path())
            .args(command.split_whitespace())
            .arg("--help")
            .output()?;
        assert!(
            output.status.success(),
            "{command}: {}",
            output.stderr_text()
        );
        assert!(output.stdout_text().contains("Usage:"), "{command}");
    }
    assert_eq!(std::fs::read_dir(temp.path())?.count(), 0);
    Ok(())
}

#[test]
fn version_matches_build_or_package_version() -> anyhow::Result<()> {
    let expected = match option_env!("OVERGIT_BUILD_VERSION") {
        Some(version) if !version.is_empty() => version,
        _ => env!("CARGO_PKG_VERSION"),
    };
    let output = Command::new(env!("CARGO_BIN_EXE_overgit"))
        .arg("--version")
        .output()?;
    output.assert_success();
    assert_eq!(output.stdout_text().trim(), format!("overgit {expected}"));
    Ok(())
}

#[test]
fn safety_help_warns_about_raw_clean_and_stash_all() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    for subcommand in ["init", "base", "attach"] {
        let output = Command::new(env!("CARGO_BIN_EXE_overgit"))
            .current_dir(temp.path())
            .args([subcommand, "--help"])
            .output()?;
        output.assert_success();
        let help = output.stdout_text();
        assert!(help.contains("git clean -xfd/-Xfd"), "{subcommand}: {help}");
        assert!(help.contains("git stash -a/--all"), "{subcommand}: {help}");
        assert!(help.contains("overgit base clean"), "{subcommand}: {help}");
        assert!(
            help.contains("overgit base stash -u")
                || (help.contains("overgit base stash") && help.contains("-u")),
            "{subcommand}: {help}"
        );
    }
    Ok(())
}

#[test]
fn help_clarifies_attach_sync_and_base_pull_workflow() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let run_help = |args: &[&str]| -> anyhow::Result<String> {
        let output = Command::new(env!("CARGO_BIN_EXE_overgit"))
            .current_dir(temp.path())
            .args(args)
            .output()?;
        output.assert_success();
        Ok(output.stdout_text().into_owned())
    };

    let root_help = run_help(&["--help"])?;
    assert!(root_help.contains("Everyday commands:"), "{root_help}");
    assert!(root_help.contains("Inspection & plumbing:"), "{root_help}");
    assert!(root_help.contains("attach"), "{root_help}");
    assert!(root_help.contains("untrack"), "{root_help}");
    assert!(!root_help.contains("recovery"), "{root_help}");
    assert!(!root_help.contains("[alias: attach]"), "{root_help}");
    assert!(
        !root_help.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed == "apply" || trimmed.starts_with("apply ")
        }),
        "{root_help}"
    );
    assert!(root_help.contains("overgit base pull"), "{root_help}");
    assert!(root_help.contains("overgit sync"), "{root_help}");
    assert!(
        root_help.contains("only restores saved overlay files"),
        "{root_help}"
    );
    assert!(
        root_help.contains("sync merges new upstream base changes"),
        "{root_help}"
    );

    let attach_help = run_help(&["attach", "--help"])?;
    let attach_flat = attach_help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(!attach_flat.contains("same command"), "{attach_help}");
    assert!(
        attach_flat.contains("without merging upstream base changes"),
        "{attach_help}"
    );
    assert!(attach_help.contains("overgit base pull"), "{attach_help}");
    assert!(attach_help.contains("overgit sync"), "{attach_help}");

    let sync_help = run_help(&["sync", "--help"])?;
    assert!(sync_help.contains("overgit base pull"), "{sync_help}");
    assert!(
        sync_help.contains("three-way merges new upstream base HEAD changes"),
        "{sync_help}"
    );
    assert!(
        sync_help.contains("unlike attach, which only restores saved overlay files"),
        "{sync_help}"
    );

    for removed_cmd in ["apply", "inspect", "restore", "recovery"] {
        let removed = Command::new(env!("CARGO_BIN_EXE_overgit"))
            .current_dir(temp.path())
            .arg(removed_cmd)
            .output()?;
        assert_eq!(removed.status.code(), Some(2), "{removed_cmd}");
        assert!(
            removed.stderr_text().contains("unrecognized subcommand"),
            "{removed_cmd}: {}",
            removed.stderr_text()
        );
    }

    for removed_args in [["add", "--force", "file"], ["add", "-f", "file"]] {
        let removed = Command::new(env!("CARGO_BIN_EXE_overgit"))
            .current_dir(temp.path())
            .args(removed_args)
            .output()?;
        assert_eq!(removed.status.code(), Some(2), "{removed_args:?}");
        assert!(
            removed.stderr_text().contains("unexpected argument"),
            "{removed_args:?}: {}",
            removed.stderr_text()
        );
    }
    Ok(())
}
