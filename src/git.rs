use anyhow::{Context as _, Result, bail};
use std::{
    ffi::OsStr,
    io::Write as _,
    path::Path,
    process::{Command, Output, Stdio},
};

pub fn scoped_command(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(cwd);
    // Repository context inherited from another Git invocation must not retarget us.
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_INDEX_VERSION",
        "GIT_QUARANTINE_PATH",
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        command.env_remove(key);
    }
    command
}

pub fn command(cwd: &Path) -> Command {
    let mut command = scoped_command(cwd);
    command
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_DIFF_OPTS");
    command.args([
        "-c",
        "core.quotePath=false",
        "-c",
        "status.showUntrackedFiles=no",
        "-c",
        "core.precomposeunicode=false",
    ]);
    command
}

const INDEX_LOCK_BACKOFF_MS: [u64; 5] = [15, 30, 60, 120, 200];

fn is_index_lock_contention(output: &Output) -> bool {
    if output.status.code() != Some(128) {
        return false;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    stderr.contains("Unable to create")
        && stderr.contains("index.lock")
        && stderr.contains("File exists")
}

fn output_once(cmd: &mut Command, input: Option<&[u8]>) -> Result<Output> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().context("cannot start Git")?;
    if let Some(input) = input {
        let result = child
            .stdin
            .take()
            .context("Git stdin unavailable")?
            .write_all(input);
        if let Err(error) = result {
            let output = child.wait_with_output()?;
            if !output.status.success() {
                return Ok(output);
            }
            return Err(error.into());
        }
    }
    Ok(child.wait_with_output()?)
}

pub fn output(cmd: &mut Command, input: Option<&[u8]>) -> Result<Output> {
    let mut out = output_once(cmd, input)?;
    for delay_ms in INDEX_LOCK_BACKOFF_MS {
        if !is_index_lock_contention(&out) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        out = output_once(cmd, input)?;
    }
    Ok(out)
}
pub fn check(output: &Output) -> Result<()> {
    if !output.status.success() {
        bail!(
            "Git exited with {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim_end()
        );
    }
    Ok(())
}
pub fn checked(cmd: &mut Command, input: Option<&[u8]>) -> Result<Vec<u8>> {
    let out = output(cmd, input)?;
    check(&out)?;
    Ok(out.stdout)
}

pub fn run(cwd: &Path, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Vec<u8>> {
    checked(command(cwd).args(args), None)
}
pub fn text(data: Vec<u8>) -> Result<String> {
    let mut text = String::from_utf8(data)?;
    // Git adds one record terminator. Any preceding newline belongs to the value,
    // including repository paths and configuration values.
    if text.ends_with('\n') {
        text.pop();
    }
    Ok(text)
}

pub fn records(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
}
pub fn fields<'a>(record: &'a [u8], invalid: &'static str) -> Result<(&'a [u8], &'a [u8])> {
    let tab = record
        .iter()
        .position(|&byte| byte == b'\t')
        .context(invalid)?;
    Ok((&record[..tab], &record[tab + 1..]))
}
/// Flags encoded by the tag in Git's ls-files -v output.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexFlags {
    pub skip: bool,
    pub assume: bool,
}
impl From<u8> for IndexFlags {
    fn from(tag: u8) -> Self {
        Self {
            skip: tag.eq_ignore_ascii_case(&b'S'),
            assume: tag.is_ascii_lowercase(),
        }
    }
}
impl IndexFlags {
    pub const ASSUME: [&str; 2] = ["--no-assume-unchanged", "--assume-unchanged"];
    pub const SKIP: [&str; 2] = ["--no-skip-worktree", "--skip-worktree"];
    pub fn options(self) -> [&'static str; 2] {
        [
            Self::SKIP[usize::from(self.skip)],
            Self::ASSUME[usize::from(self.assume)],
        ]
    }
}

pub fn flag_records(bytes: &[u8]) -> impl Iterator<Item = (&str, u8)> {
    records(bytes)
        .filter_map(|record| Some((std::str::from_utf8(record.get(2..)?).ok()?, record[0])))
}
