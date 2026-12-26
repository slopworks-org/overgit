use crate::support;

use std::os::unix::process::ExitStatusExt as _;
use support::{
    OVERGIT, OutputExt as _, Pair, Sandbox, cli_code, command, git_ok, with_git_wrapper,
};

#[test]
fn interrupted_pull_fetch_can_be_retried_cleanly() {
    let pair = Pair::new();
    Pair::commit(&pair.source, b"incoming\n", "incoming");
    let killed = with_git_wrapper(
        command(OVERGIT, &pair.destination),
        pair.temporary.path(),
        r#"
case " $* " in *" fetch "*) kill -KILL "$PPID"; exit 0 ;; esac"#,
    )
    .args(["pull", "--ff-only"])
    .output()
    .unwrap();
    assert_eq!(killed.status.signal(), Some(9));
    cli_code(&pair.destination, "pull --ff-only", 0);
    support::assert_file(&pair.destination, "f", b"incoming\n");
}

#[test]
fn pull_detects_original_overlay_staging_during_install() {
    let pair = Pair::new();
    Pair::commit(&pair.source, b"incoming\n", "incoming");
    let dest = &pair.destination;
    let head = cli_code(dest, "git rev-parse HEAD", 0).stdout;
    let out = with_git_wrapper(
        command(OVERGIT, dest),
        pair.temporary.path(),
        r#"
case " $* " in *" read-tree "*)
    if [ ! -e "$MARK" ]; then
        touch "$MARK"
        "$REAL_GIT" "$@" || exit $?
        oid=$(printf 'native staging' | "$REAL_GIT" hash-object -w --stdin) || exit $?
        "$REAL_GIT" update-index --cacheinfo "100644,$oid,f" || exit $?
        exit 0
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
fn pull_refuses_dirty_uncommitted_base_file_unless_forced() {
    let pair = Pair::new();
    std::fs::write(pair.source.join("unrelated"), b"overlay override\n").unwrap();
    cli_code(&pair.source, "add unrelated", 0);
    cli_code(&pair.source, "commit -m 'override unrelated'", 0);

    // Dirty uncommitted base edit on destination blocks pull without --force.
    std::fs::write(pair.destination.join("unrelated"), b"dirty local edit\n").unwrap();
    let head = cli_code(&pair.destination, "git rev-parse HEAD", 0).stdout;
    let refused = cli_code(&pair.destination, "pull --ff-only", 1);
    assert!(
        refused.stderr_text().contains("uncommitted changes"),
        "{}",
        refused.stderr_text()
    );
    assert_eq!(
        cli_code(&pair.destination, "git rev-parse HEAD", 0).stdout,
        head
    );
    support::assert_file(&pair.destination, "unrelated", b"dirty local edit\n");

    // With --force, pull overwrites directly with zero backups.
    cli_code(&pair.destination, "pull --ff-only --force", 0);
    support::assert_file(&pair.destination, "unrelated", b"overlay override\n");
    assert!(!pair.destination.join(".overgit/local/backups").exists());
}
