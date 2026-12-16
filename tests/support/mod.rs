#![cfg(test)]
//! Real Git repositories and the compiled overgit binary, isolated from user configuration.
#![allow(
    dead_code,
    reason = "each integration test target uses a subset of these fixtures"
)]

use std::{
    fs,
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

pub const OVERGIT: &str = env!("CARGO_BIN_EXE_overgit");
const TEST_GITCONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/gitconfig");

pub fn isolated(command: &mut Command) -> &mut Command {
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", TEST_GITCONFIG)
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Overgit Test")
        .env("GIT_COMMITTER_NAME", "Overgit Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_PAGER", "cat")
}
pub fn command(executable: &str, cwd: &Path) -> Command {
    let mut cmd = Command::new(executable);
    isolated(&mut cmd).current_dir(cwd);
    cmd
}
/// Locate a report row by its public fields, allowing additional fields.
pub fn row<'a>(
    rows: &'a serde_json::Value,
    fields: &serde_json::Value,
) -> Option<&'a serde_json::Value> {
    rows.as_array().unwrap().iter().find(|item| {
        fields
            .as_object()
            .unwrap()
            .iter()
            .all(|(key, value)| item[key] == *value)
    })
}
pub trait OutputExt {
    fn stdout_text(&self) -> std::borrow::Cow<'_, str>;
    fn stderr_text(&self) -> std::borrow::Cow<'_, str>;
    fn json(&self) -> serde_json::Value;
    fn assert_success(&self);
}
impl OutputExt for Output {
    fn stdout_text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.stdout)
    }
    fn stderr_text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.stderr)
    }
    #[track_caller]
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.stdout).unwrap()
    }
    #[track_caller]
    fn assert_success(&self) {
        assert!(self.status.success(), "{}", self.stderr_text());
    }
}

#[track_caller]
pub fn checked(cmd: &mut Command, code: i32) -> Output {
    let out = cmd.output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{} {:?} in {:?}\nstdout {}\nstderr {}",
        cmd.get_program().display(),
        cmd.get_args().collect::<Vec<_>>(),
        cmd.get_current_dir(),
        out.stdout_text(),
        out.stderr_text()
    );
    out
}
/// A shell-quoted command line or a literal argument list. Both run directly as argv.
pub trait Arguments {
    fn append(self, cmd: &mut Command) -> &mut Command;
}
impl Arguments for &str {
    fn append(self, cmd: &mut Command) -> &mut Command {
        cmd.args(shlex::split(self).expect("unbalanced quotes in test command"))
    }
}
impl Arguments for &[&str] {
    fn append(self, cmd: &mut Command) -> &mut Command {
        cmd.args(self)
    }
}
impl<const N: usize> Arguments for &[&str; N] {
    fn append(self, cmd: &mut Command) -> &mut Command {
        cmd.args(self)
    }
}
impl Arguments for &Vec<&str> {
    fn append(self, cmd: &mut Command) -> &mut Command {
        cmd.args(self)
    }
}

#[track_caller]
pub fn run(executable: &str, cwd: &Path, args: impl Arguments, code: i32) -> Output {
    checked(args.append(&mut command(executable, cwd)), code)
}
pub fn git(cwd: &Path, args: impl Arguments) -> Output {
    args.append(command("git", cwd).args(["-c", "protocol.file.allow=always"]))
        .output()
        .unwrap()
}
#[track_caller]
pub fn git_ok(cwd: &Path, args: impl Arguments) -> Vec<u8> {
    checked(
        args.append(command("git", cwd).args(["-c", "protocol.file.allow=always"])),
        0,
    )
    .stdout
}
pub fn clone_base(cwd: &Path, source: &Path, destination: &Path) {
    checked(
        command("git", cwd)
            .args(["-c", "protocol.file.allow=always", "clone"])
            .arg(source)
            .arg(destination),
        0,
    );
}
pub fn cli(cwd: &Path, args: impl Arguments) -> Output {
    args.append(&mut command(OVERGIT, cwd)).output().unwrap()
}
#[track_caller]
pub fn cli_code(cwd: &Path, args: impl Arguments, code: i32) -> Output {
    run(OVERGIT, cwd, args, code)
}
pub fn with_input(cmd: &mut Command, bytes: &[u8]) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    child.wait_with_output().unwrap()
}
pub fn with_git_wrapper(mut command: Command, directory: &Path, body: &str) -> Command {
    let path = std::env::var_os("PATH").unwrap();
    let git = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|file| {
            file.is_file()
                && file
                    .metadata()
                    .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
        })
        .unwrap();
    let bin = directory.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let wrapper = bin.join("git");
    fs::write(
        &wrapper,
        format!("#!/bin/sh\n{body}\nexec \"$REAL_GIT\" \"$@\"\n"),
    )
    .unwrap();
    fs::set_permissions(wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    command.env("REAL_GIT", git).env(
        "PATH",
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap(),
    );
    command
}

pub struct Sandbox {
    pub temporary: TempDir,
    pub root: PathBuf,
    local_only: bool,
}
impl Sandbox {
    pub fn new(files: &[(&str, &[u8])]) -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("base");
        fs::create_dir(&root).unwrap();
        let sandbox = Self {
            temporary,
            root,
            local_only: false,
        };
        sandbox.git("init --initial-branch=main");
        for (path, data) in files {
            sandbox.write(path, data);
        }
        sandbox.git("add --all");
        sandbox.git("commit --allow-empty -m base");
        sandbox
    }
    pub fn command(&self, executable: &str) -> Command {
        let mut cmd = command(executable, &self.root);
        let home = self.temporary.path();
        cmd.env("HOME", home)
            .env("TMPDIR", home)
            .env("XDG_CONFIG_HOME", home.join("config"));
        if self.local_only {
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "protocol.allow")
                .env("GIT_CONFIG_VALUE_0", "never");
        }
        cmd
    }
    pub fn without_transports(mut self) -> Self {
        self.local_only = true;
        self
    }
    pub fn init(&self) {
        self.run("init");
    }
    pub fn initialized(self) -> Self {
        self.init();
        self
    }
    #[track_caller]
    pub fn git(&self, args: impl Arguments) -> Vec<u8> {
        checked(args.append(&mut self.command("git")), 0).stdout
    }
    #[track_caller]
    pub fn cli(&self, args: impl Arguments, code: i32) -> Output {
        checked(args.append(&mut self.command(OVERGIT)), code)
    }
    #[track_caller]
    pub fn run(&self, args: impl Arguments) -> Output {
        self.cli(args, 0)
    }
    pub fn output(&self, args: impl Arguments) -> Output {
        args.append(&mut self.command(OVERGIT)).output().unwrap()
    }
    #[track_caller]
    pub fn reject(&self, args: impl Arguments) -> Output {
        let mut cmd = self.command(OVERGIT);
        let out = args.append(&mut cmd).output().unwrap();
        assert!(!out.status.success(), "unexpected success for {cmd:?}");
        out
    }
    pub fn recovery(&self, action: &str, id: &str, options: impl Arguments, code: i32) -> Output {
        let mut command = self.command(OVERGIT);
        checked(options.append(command.args(["recovery", action, id])), code)
    }
    pub fn write(&self, path: &str, data: &[u8]) {
        write(&self.root, path, data);
    }
    #[track_caller]
    pub fn read(&self, path: impl AsRef<Path>) -> Vec<u8> {
        fs::read(self.root.join(path)).unwrap()
    }
    #[track_caller]
    pub fn assert_file(&self, name: &str, expected: &[u8]) {
        assert_file(&self.root, name, expected);
    }
    pub fn files<const N: usize>(&self, paths: [&str; N]) -> [Vec<u8>; N] {
        paths.map(|path| self.read(path))
    }
    pub fn assert_paths(&self, present: &[&str], absent: &[&str]) {
        for (paths, exists) in [(present, true), (absent, false)] {
            for path in paths {
                assert_eq!(self.root.join(path).exists(), exists, "{path:?}");
            }
        }
    }
    pub fn commit_file(&self, name: &str, bytes: &[u8], message: &str) {
        self.own_file(name, bytes);
        self.run(&["commit", "-m", message]);
    }
    pub fn own_file(&self, path: &str, bytes: &[u8]) {
        self.write(path, bytes);
        self.run(&["add", path]);
    }
    pub fn commit_base(&self, paths: &[&str], message: &str) {
        let mut args = vec!["add"];
        args.extend(paths);
        self.git(&args);
        self.git(&["commit", "-m", message]);
    }
    pub fn metadata(&self) -> [Vec<u8>; 4] {
        self.files([
            ".overgit/manifest.json",
            ".overgit/gitdir/index",
            ".git/index",
            ".git/info/exclude",
        ])
    }
    pub fn mode(&self, path: &str) -> u32 {
        fs::metadata(self.root.join(path))
            .unwrap()
            .permissions()
            .mode()
    }
    pub fn chmod(&self, path: &str, mode: u32) {
        fs::set_permissions(self.root.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    /// Raw manifest bytes and both Git indexes' observable entries.
    pub fn ownership_state(&self) -> [Vec<u8>; 3] {
        [
            self.read(".overgit/manifest.json"),
            self.git("ls-files -v -z"),
            self.overlay("ls-files --stage -z"),
        ]
    }
    #[track_caller]
    pub fn assert_backups(&self, expected: &[&[u8]]) {
        let contents = backup_contents(&self.root.join(".overgit/local/backups"), Some("content"));
        for bytes in expected {
            assert!(
                contents.iter().any(|value| value == bytes),
                "missing saved bytes {bytes:?}"
            );
        }
    }
    pub fn clean_base(&self) {
        assert!(
            git_ok(&self.root, "status --porcelain=v1 --untracked-files=all").is_empty(),
            "base should be clean"
        );
        git_ok(&self.root, "add --all");
        assert!(git_ok(&self.root, "diff --cached --name-only").is_empty());
    }

    #[track_caller]
    pub fn overlay(&self, args: impl Arguments) -> Vec<u8> {
        checked(args.append(self.command(OVERGIT).arg("git")), 0).stdout
    }

    pub fn wrapped_cli(&self, script: &str) -> Command {
        with_git_wrapper(self.command(OVERGIT), self.temporary.path(), script)
    }

    pub fn overlay_input(&self, args: &[&str], input: &[u8]) -> Vec<u8> {
        self.git_input(&["--git-dir=.overgit/gitdir", "--work-tree=."], args, input)
    }
    pub fn git_input(&self, globals: &[&str], args: &[&str], input: &[u8]) -> Vec<u8> {
        let out = with_input(self.command("git").args(globals).args(args), input);
        out.assert_success();
        out.stdout
    }

    pub fn bare_remote(&self, name: &str) -> PathBuf {
        let remote = self.temporary.path().join(name);
        checked(
            self.command("git")
                .args(["init", "--bare", "--initial-branch=main"])
                .arg(&remote),
            0,
        );
        remote
    }
    pub fn init_remote(&self) -> PathBuf {
        let remote = self.bare_remote("overlay.git");
        self.run(&["init", "--remote", remote.to_str().unwrap()]);
        remote
    }
    pub fn clone_overlay(&self, remote: &Path) -> PathBuf {
        let other = self.temporary.path().join("other");
        clone_base(self.temporary.path(), &self.root, &other);
        cli_code(&other, &["clone", remote.to_str().unwrap()], 0);
        other
    }
    pub fn upstream(&self, edits: &[(&str, Option<&[u8]>)]) {
        self.run("detach");
        for (name, bytes) in edits {
            if let Some(bytes) = bytes {
                write(&self.root, name, bytes);
            } else {
                fs::remove_file(self.root.join(name)).unwrap();
            }
        }
        git_ok(&self.root, "add --all");
        git_ok(&self.root, "commit -m upstream");
        self.run("attach");
    }
}

pub fn write(root: &Path, name: &str, bytes: &[u8]) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

pub fn content(root: &Path, name: &str) -> Vec<u8> {
    fs::read(root.join(name)).unwrap()
}

#[track_caller]
pub fn assert_file(root: &Path, name: &str, expected: &[u8]) {
    assert_eq!(
        content(root, name),
        expected,
        "file {name:?} in {}",
        root.display()
    );
}
pub fn backup_contents(directory: &Path, file_name: Option<&str>) -> Vec<Vec<u8>> {
    if !directory.exists() {
        return Vec::new();
    }
    let mut output = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            output.extend(backup_contents(&path, file_name));
        } else if file_name.is_none_or(|name| path.file_name().is_some_and(|file| file == name)) {
            output.push(fs::read(path).unwrap());
        }
    }
    output
}

pub fn contains_bytes(directory: &Path, expected: &[u8]) -> bool {
    fs::read_dir(directory).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            contains_bytes(&path, expected)
        } else {
            fs::read(path).unwrap() == expected
        }
    })
}

pub fn manifest(root: &Path) -> serde_json::Value {
    serde_json::from_slice(&content(root, ".overgit/manifest.json")).unwrap()
}

pub struct Pair {
    pub temporary: TempDir,
    pub source: PathBuf,
    pub destination: PathBuf,
}
impl Pair {
    pub fn new() -> Self {
        let sandbox =
            Sandbox::new(&[("f", b"base\n"), ("unrelated", b"base only\n")]).initialized();
        sandbox.commit_file("f", b"common overlay\n", "common overlay");
        let destination = sandbox.clone_overlay(&sandbox.root.join(".overgit/gitdir"));
        Self {
            temporary: sandbox.temporary,
            source: sandbox.root,
            destination,
        }
    }
    pub fn commit(root: &Path, data: &[u8], message: &str) {
        fs::write(root.join("f"), data).unwrap();
        cli_code(root, &["commit", "-m", message], 0);
    }
}
