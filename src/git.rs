use anyhow::{Context as _, Result, bail};
use std::{
    ffi::OsStr,
    io::{BufRead as _, BufReader, Write as _},
    path::Path,
    process::{Child, ChildStdin, Command, Output, Stdio},
};

/// Git holds the prepared ref locks until commit or EOF on this private pipe.
/// A verify on HEAD locks both HEAD and its referent, even for a same-OID switch.
pub struct RefTransaction {
    child: Child,
    input: Option<ChildStdin>,
}

impl RefTransaction {
    pub fn prepare(mut command: Command, operations: &str) -> Result<Self> {
        let mut child = command
            .args(["update-ref", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take();
        let mut transaction = Self { child, input };
        let mut output = BufReader::new(
            transaction
                .child
                .stdout
                .take()
                .context("missing Git stdout")?,
        );
        let input = transaction.input.as_mut().context("missing Git stdin")?;
        write!(input, "start\n{operations}prepare\n")?;
        for expected in ["start: ok\n", "prepare: ok\n"] {
            let mut line = String::new();
            output.read_line(&mut line)?;
            anyhow::ensure!(
                line == expected,
                "Git could not prepare the reference transaction"
            );
        }
        // Keep stdout open for Git's final commit acknowledgement.
        transaction.child.stdout = Some(output.into_inner());
        Ok(transaction)
    }

    pub fn commit(mut self) -> Result<()> {
        self.input
            .take()
            .context("missing Git stdin")?
            .write_all(b"commit\n")?;
        anyhow::ensure!(
            self.child.wait()?.success(),
            "Git could not commit the reference transaction"
        );
        Ok(())
    }
}

impl Drop for RefTransaction {
    fn drop(&mut self) {
        drop(self.input.take());
        drop(self.child.wait());
    }
}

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

fn index_lock_backoff_ms(override_val: Option<&str>) -> [u64; 5] {
    match override_val.and_then(|value| value.parse::<u64>().ok()) {
        Some(ms) => [ms; 5],
        None => INDEX_LOCK_BACKOFF_MS,
    }
}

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
    let Some(input) = input else {
        return Ok(child.wait_with_output()?);
    };
    let mut stdin = child.stdin.take().context("Git stdin unavailable")?;
    // Git can emit a record for each input path before consuming the next.
    std::thread::scope(|scope| {
        let writer =
            std::thread::Builder::new().spawn_scoped(scope, move || stdin.write_all(input))?;
        let output = child.wait_with_output()?;
        let written = writer.join().ok().context("Git stdin writer failed")?;
        if output.status.success() {
            written?;
        }
        Ok(output)
    })
}

pub fn output(cmd: &mut Command, input: Option<&[u8]>) -> Result<Output> {
    let mut out = output_once(cmd, input)?;
    if is_index_lock_contention(&out) {
        let override_val = std::env::var("OVERGIT_TEST_LOCK_BACKOFF_MS").ok();
        for delay_ms in index_lock_backoff_ms(override_val.as_deref()) {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            out = output_once(cmd, input)?;
            if !is_index_lock_contention(&out) {
                break;
            }
        }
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
pub fn flag_records(bytes: &[u8]) -> impl Iterator<Item = (&str, u8)> {
    records(bytes)
        .filter_map(|record| Some((std::str::from_utf8(record.get(2..)?).ok()?, record[0])))
}

pub fn markers_remain(data: &[u8]) -> bool {
    data.split(|byte| *byte == b'\n').any(|line| {
        [b"<<<<<<<", b"=======", b">>>>>>>"].iter().any(|marker| {
            line.starts_with(*marker)
                && (line.len() == 7 || line.get(7).is_some_and(u8::is_ascii_whitespace))
        })
    })
}

pub fn merge_file(
    mut cmd: Command,
    labels: [&str; 3],
    payloads: [&[u8]; 3],
    style: Option<&str>,
) -> Result<Output> {
    let dir = tempfile::tempdir()?;
    let paths = ["ours", "base", "theirs"].map(|name| dir.path().join(name));
    for (path, data) in paths.iter().zip(payloads) {
        std::fs::write(path, data)?;
    }
    cmd.args(["merge-file", "-p"]);
    for label in labels {
        cmd.args(["-L", label]);
    }
    if let Some(style) = style.filter(|&s| s != "merge") {
        cmd.arg(format!("--{style}"));
    }
    output(cmd.args(paths), None)
}

#[cfg(test)]
#[path = "../tests/models/git_pipe.rs"]
mod pipe_tests;

#[cfg(test)]
mod tests {
    use super::{
        INDEX_LOCK_BACKOFF_MS, RefTransaction, command, index_lock_backoff_ms,
        is_index_lock_contention, run, text,
    };
    use anyhow::Result;
    use std::{
        os::unix::process::ExitStatusExt as _,
        process::{Command, Output},
    };

    fn fake_output(code: i32, stderr: &[u8]) -> Output {
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.to_vec(),
        }
    }

    #[test]
    fn index_lock_backoff_uses_default_or_valid_override() {
        assert_eq!(index_lock_backoff_ms(None), INDEX_LOCK_BACKOFF_MS);
        assert_eq!(index_lock_backoff_ms(None), [15, 30, 60, 120, 200]);
        assert_eq!(index_lock_backoff_ms(Some("1")), [1; 5]);
        assert_eq!(index_lock_backoff_ms(Some("0")), [0; 5]);
        assert_eq!(index_lock_backoff_ms(Some("")), INDEX_LOCK_BACKOFF_MS);
        assert_eq!(index_lock_backoff_ms(Some("abc")), INDEX_LOCK_BACKOFF_MS);
    }

    #[test]
    fn index_lock_contention_requires_exit_128_and_all_phrases() {
        assert!(is_index_lock_contention(&fake_output(
            128,
            b"fatal: Unable to create '/repo/.git/index.lock': File exists.\n",
        )));
        assert!(!is_index_lock_contention(&fake_output(
            1,
            b"fatal: Unable to create '/repo/.git/index.lock': File exists.\n",
        )));
        assert!(!is_index_lock_contention(&fake_output(
            128,
            b"fatal: cannot open '/repo/.git/index.lock': File exists.\n",
        )));
        assert!(!is_index_lock_contention(&fake_output(
            128,
            b"fatal: Unable to create '/repo/.git/HEAD.lock': File exists.\n",
        )));
        assert!(!is_index_lock_contention(&fake_output(
            128,
            b"fatal: Unable to create '/repo/.git/index.lock': Permission denied.\n",
        )));
    }

    #[test]
    fn ref_transaction_drop_reaps_child_and_releases_ref_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        run(root, ["init"])?;
        run(root, ["config", "user.name", "Test"])?;
        run(root, ["config", "user.email", "test@example.com"])?;
        run(root, ["commit", "--allow-empty", "-m", "init"])?;
        let head = text(run(root, ["rev-parse", "HEAD"])?)?;

        let tx = RefTransaction::prepare(command(root), &format!("verify HEAD {head}\n"))?;
        let child_pid = tx.child.id();
        drop(tx);

        let ps = Command::new("ps")
            .args(["-o", "ppid=", "-p", &child_pid.to_string()])
            .output()?;
        let parent_pid = String::from_utf8_lossy(&ps.stdout).trim().to_owned();
        let still_owned =
            ps.status.success() && parent_pid.parse::<u32>().ok() == Some(std::process::id());
        assert!(
            !still_owned,
            "RefTransaction::drop left child pid {child_pid} unreaped (ppid={parent_pid:?})"
        );

        let followup = RefTransaction::prepare(
            command(root),
            &format!("create refs/heads/followup {head}\n"),
        )?;
        followup.commit()?;
        assert_eq!(
            text(run(root, ["rev-parse", "refs/heads/followup"])?)?,
            head
        );
        Ok(())
    }
}
