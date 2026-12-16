mod support;

use std::{fs, os::unix::process::ExitStatusExt as _};
use support::{
    OVERGIT, OutputExt as _, Pair, Sandbox, cli_code, command, git_ok, with_git_wrapper,
};

#[test]
fn interrupted_pull_setup_can_be_retried_without_a_partial_session() {
    let pair = Pair::new();
    Pair::commit(&pair.source, b"incoming\n", "incoming");
    let killed = with_git_wrapper(
        command(OVERGIT, &pair.destination),
        pair.temporary.path(),
        r#"
case " $* " in *" clone --shared --no-checkout "*) kill -KILL "$PPID"; exit 0 ;; esac"#,
    )
    .args(["pull", "--ff-only"])
    .output()
    .unwrap();
    assert_eq!(killed.status.signal(), Some(9));
    cli_code(&pair.destination, "pull --ff-only", 0);
    support::assert_file(&pair.destination, "f", b"incoming\n");
}

#[test]
fn pull_detects_original_overlay_staging_during_object_import() {
    let pair = Pair::new();
    Pair::commit(&pair.source, b"incoming\n", "incoming");
    let dest = &pair.destination;
    let head = cli_code(dest, "git rev-parse HEAD", 0).stdout;
    let out = with_git_wrapper(
        command(OVERGIT, dest),
        pair.temporary.path(),
        r#"
case " $* " in *" fetch --quiet --no-tags --no-write-fetch-head "*)
    if [ ! -e "$MARK" ]; then
        touch "$MARK"
        oid=$(printf 'native staging' | "$REAL_GIT" hash-object -w --stdin) || exit $?
        "$REAL_GIT" update-index --cacheinfo "100644,$oid,f" || exit $?
    fi ;;
esac"#,
    )
    .env("MARK", pair.temporary.path().join("import"))
    .args(["pull", "--ff-only"])
    .output()
    .unwrap();
    assert!(pair.temporary.path().join("import").exists());
    assert_eq!(out.status.code(), Some(1), "{}", out.stderr_text());
    assert_eq!(cli_code(dest, "git rev-parse HEAD", 0).stdout, head);
    assert_eq!(cli_code(dest, "git show :f", 0).stdout, b"native staging");
    cli_code(dest, "pull --abort", 0);
    support::assert_file(dest, "f", b"common overlay\n");
}

#[test]
fn clone_retries_after_git_created_the_repository_before_populating_its_index() {
    let repo = Sandbox::new(&[]).initialized();
    repo.commit_file("note", b"overlay payload", "own");
    let dest = repo.temporary.path().join("clone");
    support::clone_base(repo.temporary.path(), &repo.root, &dest);
    let source = repo.root.join(".overgit/gitdir");
    let args = ["clone", source.to_str().unwrap()];
    let killed = with_git_wrapper(
        command(OVERGIT, &dest),
        repo.temporary.path(),
        r#"
case " $* " in *" reset --mixed HEAD "*) kill -KILL "$PPID"; exit 0 ;; esac"#,
    )
    .args(args)
    .output()
    .unwrap();
    assert_eq!(killed.status.signal(), Some(9));
    assert!(!dest.join(".overgit/gitdir/index").exists());
    cli_code(&dest, &args, 0);
    support::assert_file(&dest, "note", b"overlay payload");
    assert!(git_ok(&dest, "status --porcelain -uall").is_empty());
}

#[test]
fn interrupted_initialization_keeps_overlay_metadata_out_of_base_git() {
    let repo = Sandbox::new(&[]);
    let killed = repo
        .wrapped_cli(
            r#"
case " $* " in *" commit -m overgit: initialise overlay "*) kill -KILL "$PPID"; exit 0 ;; esac"#,
        )
        .arg("init")
        .output()
        .unwrap();
    assert_eq!(killed.status.signal(), Some(9));
    assert!(repo.git("status --porcelain -uall").is_empty());
    repo.run("commit -m finish");
    assert!(repo.git("status --porcelain -uall").is_empty());
}

#[test]
fn pull_publishes_changes_to_symbolic_references_or_refuses_before_installing() {
    let pair = Pair::new();
    Pair::commit(&pair.source, b"incoming\n", "incoming");
    Pair::commit(&pair.destination, b"local\n", "local");
    let dest = &pair.destination;
    let head = cli_code(dest, "git rev-parse HEAD", 0).stdout;
    cli_code(dest, "pull --no-rebase", 3);
    fs::write(dest.join(".overgit/local/pull/tree/f"), b"resolved\n").unwrap();
    cli_code(dest, "pull --git add f", 0);
    cli_code(
        dest,
        "pull --git symbolic-ref refs/remotes/archive/primary refs/heads/main",
        0,
    );
    cli_code(
        dest,
        "pull --git symbolic-ref refs/remotes/archive/HEAD refs/remotes/archive/primary",
        0,
    );
    cli_code(
        dest,
        "pull --git symbolic-ref refs/remotes/future/HEAD refs/remotes/future/main",
        0,
    );
    cli_code(dest, "pull --continue", 1);
    assert_eq!(cli_code(dest, "git rev-parse HEAD", 0).stdout, head);
    assert_eq!(
        cli_code(
            dest,
            "pull --git symbolic-ref --no-recurse refs/remotes/future/HEAD",
            0
        )
        .stdout,
        b"refs/remotes/future/main\n"
    );
    cli_code(
        dest,
        "pull --git symbolic-ref --delete refs/remotes/future/HEAD",
        0,
    );
    let installed = support::cli(dest, "pull --continue");
    if installed.status.success() {
        assert_eq!(
            cli_code(
                dest,
                "git symbolic-ref --no-recurse refs/remotes/archive/HEAD",
                0
            )
            .stdout,
            b"refs/remotes/archive/primary\n"
        );
    } else {
        assert!(
            installed.stderr_text().contains("symbolic"),
            "{}",
            installed.stderr_text()
        );
        assert_eq!(cli_code(dest, "git rev-parse HEAD", 0).stdout, head);
        support::assert_file(dest, "f", b"local\n");
        cli_code(dest, "pull --abort", 0);
    }
}
