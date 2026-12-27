#![cfg(test)]
//! Real Git repositories and the compiled overgit binary, isolated from user configuration.
#![allow(
    dead_code,
    reason = "each integration test target uses a subset of these fixtures"
)]

use sha2::{Digest as _, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Write as _,
    os::unix::{
        ffi::OsStrExt as _,
        fs::{MetadataExt as _, PermissionsExt as _, symlink},
    },
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::OnceLock,
    time::{Duration, SystemTime},
};
use tempfile::TempDir;

pub const OVERGIT: &str = env!("CARGO_BIN_EXE_overgit");
pub fn overgit_bin() -> &'static str {
    static BIN: OnceLock<String> = OnceLock::new();
    BIN.get_or_init(|| {
        std::env::var("OVERGIT_BIN")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| OVERGIT.to_owned())
    })
    .as_str()
}
const TEST_GITCONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/gitconfig");
const TEMPLATE_CACHE_VERSION: &[u8] = b"overgit-test-template-v3\0";
const SINGLE_F_FIXTURE: &[(&str, &[u8])] = &[("f", b"base\n")];

#[cfg(target_os = "linux")]
fn shm_has_adequate_space(mountinfo: &str, meminfo: &str) -> bool {
    const MIN_SHM_KIB: u64 = 512 * 1024;
    const MIN_MEM_AVAILABLE_KIB: u64 = 1024 * 1024;

    let size_opt = mountinfo.lines().rev().find_map(|line| {
        let (left, right) = line.split_once(" - ")?;
        if left.split_whitespace().nth(4)? != "/dev/shm" {
            return None;
        }
        let super_opts = right.split_whitespace().nth(2)?;
        super_opts
            .split(',')
            .find_map(|opt| opt.strip_prefix("size="))
    });
    if let Some(size) = size_opt {
        let kib = if let Some(n) = size.strip_suffix(['k', 'K']) {
            n.parse::<u64>().ok()
        } else if let Some(n) = size.strip_suffix(['m', 'M']) {
            n.parse::<u64>().ok().and_then(|v| v.checked_mul(1024))
        } else if let Some(n) = size.strip_suffix(['g', 'G']) {
            n.parse::<u64>()
                .ok()
                .and_then(|v| v.checked_mul(1024 * 1024))
        } else {
            None
        };
        return kib.is_some_and(|v| v >= MIN_SHM_KIB);
    }
    meminfo
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("MemAvailable:")?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
        .is_some_and(|v| v >= MIN_MEM_AVAILABLE_KIB)
}

fn temp_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        if std::env::var_os("TMPDIR").is_some_and(|val| !val.is_empty()) {
            return std::env::temp_dir();
        }
        #[cfg(target_os = "linux")]
        {
            let shm = Path::new("/dev/shm");
            let has_space = fs::read_to_string("/proc/self/mountinfo")
                .ok()
                .zip(fs::read_to_string("/proc/meminfo").ok())
                .is_some_and(|(mountinfo, meminfo)| shm_has_adequate_space(&mountinfo, &meminfo));
            if has_space && shm.is_dir() && tempfile::tempfile_in(shm).is_ok() {
                return shm.to_path_buf();
            }
        }
        std::env::temp_dir()
    })
}

fn current_uid() -> u32 {
    static UID: OnceLock<u32> = OnceLock::new();
    *UID.get_or_init(|| {
        #[cfg(target_os = "linux")]
        if let Ok(meta) = fs::metadata("/proc/self") {
            return meta.uid();
        }
        let probe = tempfile::NamedTempFile::new_in(temp_root()).unwrap();
        probe.as_file().metadata().unwrap().uid()
    })
}

fn find_executable_git(path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join("git"))
        .find(|file| {
            file.is_file()
                && file
                    .metadata()
                    .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
        })
}

fn real_git_dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        #[cfg(target_os = "macos")]
        {
            let env_path = std::env::var_os("PATH")?;
            if find_executable_git(&env_path).as_deref() == Some(Path::new("/usr/bin/git")) {
                let resolved = Command::new("xcrun")
                    .args(["-f", "git"])
                    .output()
                    .ok()
                    .filter(|out| out.status.success())
                    .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
                    .filter(|path| path.is_file())
                    .or_else(|| {
                        let clt = PathBuf::from("/Library/Developer/CommandLineTools/usr/bin/git");
                        clt.is_file().then_some(clt)
                    });
                return resolved.and_then(|path| path.parent().map(Path::to_path_buf));
            }
        }
        None
    })
    .as_deref()
}

fn test_path() -> OsString {
    static PATH: OnceLock<OsString> = OnceLock::new();
    PATH.get_or_init(|| {
        let current = std::env::var_os("PATH").unwrap();
        if let Some(dir) = real_git_dir() {
            std::env::join_paths(
                std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&current)),
            )
            .unwrap()
        } else {
            current
        }
    })
    .clone()
}

fn empty_git_template_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = temp_root().join(format!("overgit-test-git-template-{}", current_uid()));
        fs::create_dir_all(dir.join("hooks")).unwrap();
        fs::create_dir_all(dir.join("info")).unwrap();
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join("info/exclude"))
        {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => panic!("failed to create template info/exclude: {err}"),
        }
        dir
    })
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut out, "{byte:02x}").unwrap();
    }
    out
}

fn hash_file_metadata(hasher: &mut Sha256, path: &Path) {
    let canonical = fs::canonicalize(path).unwrap();
    let meta = fs::metadata(&canonical).unwrap();
    hasher.update(canonical.as_os_str().as_bytes());
    hasher.update([0]);
    hasher.update(meta.len().to_le_bytes());
    hasher.update(meta.dev().to_le_bytes());
    // Omit inode: Cargo may re-clone the uplifted binary with a new inode and preserved mtime.
    let modified = meta
        .modified()
        .unwrap()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    hasher.update(modified.as_secs().to_le_bytes());
    hasher.update(modified.subsec_nanos().to_le_bytes());
    hasher.update([0]);
}

fn prune_stale_templates(cache_parent: &Path, current: &Path) {
    const MAX_AGE: Duration = Duration::from_secs(3600);
    let Ok(entries) = fs::read_dir(cache_parent) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if now.duration_since(modified).is_ok_and(|age| age > MAX_AGE) {
            drop(fs::remove_dir_all(&path));
        }
    }
}

fn template_cache_root() -> &'static Path {
    static CACHE_ROOT: OnceLock<PathBuf> = OnceLock::new();
    CACHE_ROOT.get_or_init(|| {
        let mut hasher = Sha256::new();
        hasher.update(TEMPLATE_CACHE_VERSION);

        hash_file_metadata(&mut hasher, Path::new(overgit_bin()));

        let real_git = find_executable_git(&test_path()).expect("git executable not found");
        hash_file_metadata(&mut hasher, &real_git);

        hasher.update(fs::read(TEST_GITCONFIG).unwrap());

        let fingerprint = hex_encode(&hasher.finalize());
        let cache_parent = temp_root().join(format!("overgit-test-templates-{}", current_uid()));
        let root = cache_parent.join(fingerprint);
        let is_new = !root.exists();
        fs::create_dir_all(&root).unwrap();
        if is_new {
            prune_stale_templates(&cache_parent, &root);
        }
        root
    })
}

fn base_empty_template() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        ensure_cached_template("base-empty", |staging| {
            let payload = staging.join("template");
            fs::create_dir(&payload).unwrap();
            checked(
                sandbox_command("git", &payload, staging, false)
                    .args(["init", "--initial-branch=main"]),
                0,
            );
            checked(
                sandbox_command("git", &payload, staging, false).args([
                    "commit",
                    "--allow-empty",
                    "-m",
                    "base",
                ]),
                0,
            );
        })
    })
}

fn base_single_f_template() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        ensure_cached_template("base-single-f", |staging| {
            let payload = staging.join("template");
            copy_dir_all(base_empty_template(), &payload);
            for (path, data) in SINGLE_F_FIXTURE {
                write(&payload, path, data);
            }
            checked(
                sandbox_command("git", &payload, staging, false).args(["add", "--all"]),
                0,
            );
            checked(
                sandbox_command("git", &payload, staging, false).args([
                    "commit",
                    "--amend",
                    "--allow-empty",
                    "-m",
                    "base",
                ]),
                0,
            );
        })
    })
}

fn overlay_layer_template() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        ensure_cached_template("overlay-layer", |staging| {
            let work = staging.join("work");
            copy_dir_all(base_empty_template(), &work);
            checked(
                sandbox_command(overgit_bin(), &work, staging, false).arg("init"),
                0,
            );
            let payload = staging.join("template");
            fs::create_dir_all(payload.join(".git/info")).unwrap();
            fs::rename(work.join(".overgit"), payload.join(".overgit")).unwrap();
            fs::rename(
                work.join(".git/info/exclude"),
                payload.join(".git/info/exclude"),
            )
            .unwrap();
        })
    })
}

fn can_use_overlay_layer(files: &[(&str, &[u8])]) -> bool {
    files.iter().all(|(path, _)| {
        let first = Path::new(path).components().next();
        let is_git_or_overlay = matches!(
            first,
            Some(std::path::Component::Normal(name))
                if name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".overgit")
        );
        let is_gitignore = Path::new(path)
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(".gitignore"));
        !is_git_or_overlay && !is_gitignore
    })
}

fn backdate_tree(dir: &Path, mtime: SystemTime) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        let ft = meta.file_type();
        if ft.is_dir() {
            backdate_tree(&path, mtime);
        } else if ft.is_file() {
            let mode = meta.permissions().mode();
            let opened = fs::OpenOptions::new().write(true).open(&path);
            let (file, restore_mode) = match opened {
                Ok(file) => (file, None),
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    fs::set_permissions(&path, fs::Permissions::from_mode(mode | 0o200)).unwrap();
                    (
                        fs::OpenOptions::new().write(true).open(&path).unwrap(),
                        Some(mode),
                    )
                }
                Err(err) => panic!("cannot backdate {}: {err}", path.display()),
            };
            file.set_modified(mtime).unwrap();
            drop(file);
            if let Some(original) = restore_mode {
                fs::set_permissions(&path, fs::Permissions::from_mode(original)).unwrap();
            }
        }
    }
}

fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from).unwrap();
        let ft = meta.file_type();
        if ft.is_dir() {
            copy_dir_all(&from, &to);
        } else if ft.is_symlink() {
            let target = fs::read_link(&from).unwrap();
            symlink(target, &to).unwrap();
        } else if ft.is_file() {
            fs::copy(&from, &to).unwrap();
        }
    }
}

fn ensure_cached_template(key: &str, build: impl FnOnce(&Path)) -> PathBuf {
    let cache_root = template_cache_root();
    let target = cache_root.join(key);
    if target.is_dir() {
        return target;
    }
    let staging = tempfile::Builder::new()
        .prefix(&format!("{key}.tmp."))
        .tempdir_in(cache_root)
        .unwrap();
    build(staging.path());
    let payload = staging.path().join("template");
    backdate_tree(&payload, SystemTime::now() - Duration::from_secs(2));
    if let Err(err) = fs::rename(&payload, &target) {
        if target.is_dir() {
            return target;
        }
        panic!(
            "failed to publish template {} from {}: {err}",
            target.display(),
            payload.display()
        );
    }
    target
}

fn sandbox_command(executable: &str, cwd: &Path, home: &Path, local_only: bool) -> Command {
    let mut cmd = command(executable, cwd);
    cmd.env("HOME", home)
        .env("TMPDIR", home)
        .env("XDG_CONFIG_HOME", home.join("config"));
    if local_only {
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "protocol.allow")
            .env("GIT_CONFIG_VALUE_0", "never");
    }
    cmd
}

fn rewrite_origin_url(config_path: &Path, new_url: &Path) {
    let text = fs::read_to_string(config_path).unwrap();
    let mut in_origin = false;
    let mut replaced = false;
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_origin = trimmed == r#"[remote "origin"]"#;
        } else if in_origin && trimmed.starts_with("url = ") {
            let ending = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            out.push_str("\turl = ");
            out.push_str(new_url.to_str().unwrap());
            out.push_str(ending);
            replaced = true;
            continue;
        }
        out.push_str(line);
    }
    assert!(
        replaced,
        "missing remote.origin.url in {}",
        config_path.display()
    );
    fs::write(config_path, out).unwrap();
}

pub fn isolated(command: &mut Command) -> &mut Command {
    command
        .env_clear()
        .env("PATH", test_path())
        .env("GIT_CONFIG_GLOBAL", TEST_GITCONFIG)
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TEMPLATE_DIR", empty_git_template_dir())
        .env("GIT_AUTHOR_NAME", "Overgit Test")
        .env("GIT_COMMITTER_NAME", "Overgit Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_PAGER", "cat")
        .env("OVERGIT_TEST_LOCK_BACKOFF_MS", "1")
}
pub fn command(executable: &str, cwd: &Path) -> Command {
    let resolved = if executable == OVERGIT {
        overgit_bin()
    } else {
        executable
    };
    let mut cmd = Command::new(resolved);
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
    let path = test_path();
    let git = find_executable_git(&path).unwrap();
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
    can_overlay_init: bool,
    pristine: std::cell::Cell<bool>,
}
impl Sandbox {
    pub fn new(files: &[(&str, &[u8])]) -> Self {
        let temporary = tempfile::tempdir_in(temp_root()).unwrap();
        let root = temporary.path().join("base");
        if files.is_empty() {
            copy_dir_all(base_empty_template(), &root);
        } else if files == SINGLE_F_FIXTURE {
            copy_dir_all(base_single_f_template(), &root);
        } else {
            copy_dir_all(base_empty_template(), &root);
            for (path, data) in files {
                write(&root, path, data);
            }
            checked(
                sandbox_command("git", &root, temporary.path(), false).args(["add", "--all"]),
                0,
            );
            checked(
                sandbox_command("git", &root, temporary.path(), false).args([
                    "commit",
                    "--amend",
                    "--allow-empty",
                    "-m",
                    "base",
                ]),
                0,
            );
        }
        Self {
            temporary,
            root,
            local_only: false,
            can_overlay_init: can_use_overlay_layer(files),
            pristine: std::cell::Cell::new(true),
        }
    }
    pub fn command(&self, executable: &str) -> Command {
        sandbox_command(
            executable,
            &self.root,
            self.temporary.path(),
            self.local_only,
        )
    }
    pub fn without_transports(mut self) -> Self {
        self.local_only = true;
        self
    }
    pub fn init(&self) {
        self.pristine.set(false);
        self.run("init");
    }
    pub fn initialized(self) -> Self {
        if self.pristine.get() && self.can_overlay_init && !self.root.join(".overgit").exists() {
            let layer = overlay_layer_template();
            copy_dir_all(&layer.join(".overgit"), &self.root.join(".overgit"));
            fs::copy(
                layer.join(".git/info/exclude"),
                self.root.join(".git/info/exclude"),
            )
            .unwrap();
            self.pristine.set(false);
            return self;
        }
        self.init();
        self
    }
    #[track_caller]
    pub fn git(&self, args: impl Arguments) -> Vec<u8> {
        self.pristine.set(false);
        checked(args.append(&mut self.command("git")), 0).stdout
    }
    #[track_caller]
    pub fn cli(&self, args: impl Arguments, code: i32) -> Output {
        self.pristine.set(false);
        checked(args.append(&mut self.command(OVERGIT)), code)
    }
    #[track_caller]
    pub fn run(&self, args: impl Arguments) -> Output {
        self.cli(args, 0)
    }
    pub fn output(&self, args: impl Arguments) -> Output {
        self.pristine.set(false);
        args.append(&mut self.command(OVERGIT)).output().unwrap()
    }
    #[track_caller]
    pub fn reject(&self, args: impl Arguments) -> Output {
        self.pristine.set(false);
        let mut cmd = self.command(OVERGIT);
        let out = args.append(&mut cmd).output().unwrap();
        assert!(!out.status.success(), "unexpected success for {cmd:?}");
        out
    }
    pub fn write(&self, path: &str, data: &[u8]) {
        self.pristine.set(false);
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
        self.pristine.set(false);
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
        self.pristine.set(false);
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
        let cached = ensure_cached_template("pair-init", |staging| {
            let sandbox =
                Sandbox::new(&[("f", b"base\n"), ("unrelated", b"base only\n")]).initialized();
            sandbox.commit_file("f", b"common overlay\n", "common overlay");
            let destination = sandbox.clone_overlay(&sandbox.root.join(".overgit/gitdir"));
            let payload = staging.join("template");
            copy_dir_all(&sandbox.root, &payload.join("base"));
            copy_dir_all(&destination, &payload.join("other"));
        });
        let temporary = tempfile::tempdir_in(temp_root()).unwrap();
        let source = temporary.path().join("base");
        let destination = temporary.path().join("other");
        copy_dir_all(&cached.join("base"), &source);
        copy_dir_all(&cached.join("other"), &destination);
        rewrite_origin_url(&destination.join(".git/config"), &source);
        rewrite_origin_url(
            &destination.join(".overgit/gitdir/config"),
            &source.join(".overgit/gitdir"),
        );
        Self {
            temporary,
            source,
            destination,
        }
    }
    pub fn commit(root: &Path, data: &[u8], message: &str) {
        fs::write(root.join("f"), data).unwrap();
        cli_code(root, &["commit", "-m", message], 0);
    }
}
