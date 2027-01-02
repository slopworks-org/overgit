use crate::support;
use anyhow::{Result, bail};
use sha2::{Digest as _, Sha256};
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::{PermissionsExt as _, symlink},
    path::PathBuf,
    process::{Command, Output},
    sync::Arc,
    thread,
};
use support::{Arguments as _, OutputExt as _, checked};
use tempfile::TempDir;
use tiny_http::{Response, Server};

struct TestServer {
    base_url: String,
    http: Arc<Server>,
    worker: Option<thread::JoinHandle<()>>,
}
impl TestServer {
    fn start(routes: HashMap<String, Vec<u8>>) -> Result<Self> {
        let http = Arc::new(Server::http("127.0.0.1:0").map_err(anyhow::Error::from_boxed)?);
        let base_url = format!("http://{}", http.server_addr());
        let listener = http.clone();
        let worker = thread::spawn(move || {
            for request in listener.incoming_requests() {
                let (code, data) = routes
                    .get(request.url())
                    .map_or((404, &[][..]), |data| (200, data.as_slice()));
                drop(request.respond(Response::from_data(data).with_status_code(code)));
            }
        });
        Ok(Self {
            base_url,
            http,
            worker: Some(worker),
        })
    }
}
impl Drop for TestServer {
    fn drop(&mut self) {
        self.http.unblock();
        if let Some(worker) = self.worker.take()
            && let Err(panic) = worker.join()
        {
            std::panic::resume_unwind(panic);
        }
    }
}
fn target_triple() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-gnu"),
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        other => bail!("unsupported test platform: {other:?}"),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct Release {
    version: String,
    tag: String,
    commit: &'static str,
}

fn current_version() -> &'static str {
    match option_env!("OVERGIT_BUILD_VERSION") {
        Some(version) if !version.is_empty() => version,
        _ => env!("CARGO_PKG_VERSION"),
    }
}

fn parse_current_version() -> (&'static str, u64) {
    let version = current_version();
    if let Some((base, suffix)) = version.split_once("-main.")
        && let Some((rev, _)) = suffix.split_once(".g")
        && let Ok(rev) = rev.parse::<u64>()
    {
        return (base, rev);
    }
    let core = version.split(['-', '+']).next().unwrap_or(version);
    (core, 0)
}

impl Release {
    fn main(base: &str, rev: u64, sha: &str, commit: &'static str) -> Self {
        Self {
            version: format!("{base}-main.{rev}.g{sha}"),
            tag: format!("main-{rev}-g{sha}"),
            commit,
        }
    }

    fn newer(offset: u64, sha: &str, commit: &'static str) -> Self {
        let (base, rev) = parse_current_version();
        Self::main(base, rev + offset, sha, commit)
    }

    fn new_build() -> Self {
        Self::newer(2, "1234567", "1234567890abcdef1234567890abcdef12345678")
    }

    fn other_build() -> Self {
        Self::newer(1, "abcdef0", "abcdef0123456789abcdef0123456789abcdef01")
    }

    fn old_build() -> Self {
        Self::main(
            "0.0.0",
            1,
            "abcdef0",
            "abcdef0123456789abcdef0123456789abcdef01",
        )
    }

    fn routes(&self, reported: Option<&str>) -> Result<HashMap<String, Vec<u8>>> {
        let work = TempDir::new()?;
        let stem = format!("overgit-v{}-{}", self.version, target_triple()?);
        let dir = work.path().join(&stem);
        fs::create_dir(&dir)?;
        let bin = dir.join("overgit");
        let mut manifest = format!("version={}\ntag={}\n", self.version, self.tag);
        if let Some(version) = reported {
            use std::fmt::Write as _;
            writeln!(manifest, "commit={}", self.commit)?;
            fs::write(&bin, format!("#!/bin/sh\necho \"overgit {version}\"\n"))?;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
        } else {
            symlink("/bin/sh", &bin)?;
        }
        let archive_name = format!("{stem}.tar.gz");
        let archive_path = work.path().join(&archive_name);
        let status = Command::new("tar")
            .args(["-C"])
            .arg(work.path())
            .args(["-czf"])
            .arg(&archive_path)
            .arg(&stem)
            .status()?;
        assert!(status.success());
        let archive = fs::read(&archive_path)?;
        let sum = sha256_hex(&archive);
        Ok(HashMap::from([
            ("/channel-main/channel.kv".into(), manifest.into_bytes()),
            (
                format!("/{}/SHA256SUMS", self.tag),
                format!("{sum}  {archive_name}\n").into_bytes(),
            ),
            (format!("/{}/{archive_name}", self.tag), archive),
        ]))
    }
    fn serve(&self) -> Result<TestServer> {
        TestServer::start(self.routes(Some(&self.version))?)
    }
}

struct Installation {
    temp: TempDir,
    bin: PathBuf,
    config: PathBuf,
}
impl Installation {
    fn new() -> Result<Self> {
        let temp = TempDir::new()?;
        let dir = temp.path().join("bin");
        fs::create_dir(&dir)?;
        let bin = dir.join("overgit");
        // Keep the writable executable descriptor out of concurrent test children.
        Command::new("cp")
            .arg(support::OVERGIT)
            .arg(&bin)
            .output()?
            .assert_success();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
        Ok(Self {
            config: temp.path().join("config"),
            temp,
            bin,
        })
    }
    fn command(&self, url: &str) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.current_dir(self.temp.path())
            .env("XDG_CONFIG_HOME", &self.config)
            .env("OVERGIT_UPDATE_BASE_URL", url);
        cmd
    }
    fn update(&self, server: &TestServer, args: &str, code: i32) -> Output {
        checked(
            args.append(self.command(&server.base_url).arg("update")),
            code,
        )
    }
    fn channel(&self) -> PathBuf {
        self.config.join("overgit/update-channel")
    }
    fn version(&self, version: &str) {
        let output = checked(Command::new(&self.bin).arg("--version"), 0);
        assert_eq!(output.stdout_text().trim(), format!("overgit {version}"));
    }
    fn rejected(&self, routes: HashMap<String, Vec<u8>>, args: &str, error: &str) -> Result<()> {
        let server = TestServer::start(routes)?;
        let out = self.update(&server, args, 1);
        let stderr = out.stderr_text();
        let flat = stderr.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains(error), "{stderr}");
        Ok(())
    }
}

#[test]
fn checking_an_update_keeps_the_binary_and_channel_untouched() -> Result<()> {
    let app = Installation::new()?;
    let bytes = fs::read(&app.bin)?;
    let new = Release::new_build();
    let server = new.serve()?;
    let result = app.update(&server, "--check --channel main", 0);
    assert!(
        result
            .stdout_text()
            .contains(&format!("{} available (channel: main)", new.version))
    );
    assert!(
        checked(
            app.command(&server.base_url)
                .args(["-q", "update", "--check"]),
            0
        )
        .stdout
        .is_empty()
    );
    assert_eq!(fs::read(&app.bin)?, bytes);
    assert!(!app.channel().exists());
    Ok(())
}

#[test]
fn installing_replaces_only_the_executable_target() -> Result<()> {
    for (release, link) in [
        (Release::new_build(), false),
        (Release::other_build(), true),
    ] {
        let mut app = Installation::new()?;
        let target = app.bin.clone();
        if link {
            app.bin = app.temp.path().join("linked-overgit");
            symlink(&target, &app.bin)?;
        }
        let server = release.serve()?;
        let flags = if link { "" } else { "--channel main" };
        let result = app.update(&server, flags, 0);
        assert!(result.stdout_text().contains("Updated overgit"));
        assert!(
            result
                .stdout_text()
                .contains(&format!("{} (channel: main)", release.version))
        );
        assert_eq!(fs::read_dir(target.parent().unwrap())?.count(), 1);
        if link {
            assert!(fs::symlink_metadata(&app.bin)?.is_symlink());
            assert_eq!(fs::read_link(&app.bin)?, target);
        } else {
            assert_eq!(fs::read_to_string(app.channel())?, "main\n");
        }
        app.version(&release.version);
    }
    Ok(())
}

#[test]
fn up_to_date_builds_are_replaced_only_with_force() -> Result<()> {
    let app = Installation::new()?;
    let before = fs::read(&app.bin)?;
    let old = Release::old_build();
    let server = old.serve()?;
    let result = app.update(&server, "", 0);
    assert!(
        result
            .stdout_text()
            .contains("already up to date (channel: main)")
    );
    assert_eq!(fs::read(&app.bin)?, before);
    app.update(&server, "--force", 0);
    app.version(&old.version);
    Ok(())
}

#[test]
fn damaged_releases_leave_the_executable_and_channel_intact() -> Result<()> {
    let app = Installation::new()?;
    let before = fs::read(&app.bin)?;
    let new = Release::new_build();
    let old = Release::old_build();
    let archive = format!("overgit-v{}-{}.tar.gz", new.version, target_triple()?);
    for (name, expected) in [
        (archive.as_str(), "checksum mismatch"),
        ("other.tar.gz", "does not include a build for"),
    ] {
        let mut routes = new.routes(Some(&new.version))?;
        routes.insert(
            format!("/{}/SHA256SUMS", new.tag),
            format!("{}  {name}\n", "0".repeat(64)).into_bytes(),
        );
        app.rejected(routes, "--channel main", expected)?;
    }
    for (reported, expected) in [
        (Some(old.version.as_str()), "expected"),
        (None, "not a regular file"),
    ] {
        app.rejected(new.routes(reported)?, "", expected)?;
    }
    assert_eq!(fs::read(&app.bin)?, before);
    assert!(!app.channel().exists());
    Ok(())
}

#[test]
fn invalid_manifests_options_and_channels_are_refused() -> Result<()> {
    let app = Installation::new()?;
    for manifest in [
        "version=0.1.0-main.99.g1234567\ntag=../evil\n",
        "version=0.1.0-main.99.g1234567\ntag=main-99-g1234567\ntag=main-99-g1234567\n",
        "version=0.1.0-main.99.g1234567\ntag=main-99-g1234567\ncommit=0000000\n",
        "version=01.0.0-main.1.g1234567\ntag=main-1-g1234567\n",
    ] {
        let routes = HashMap::from([(
            "/channel-main/channel.kv".into(),
            manifest.as_bytes().to_vec(),
        )]);
        app.rejected(routes, "--check", "invalid main channel manifest")?;
    }
    let server = Release::old_build().serve()?;
    for args in ["--channel nightly", "--check --force"] {
        app.update(&server, args, 2);
    }
    fs::create_dir_all(app.channel().parent().unwrap())?;
    fs::write(app.channel(), "bogus\n")?;
    assert!(
        app.update(&server, "--check", 1)
            .stderr_text()
            .contains("unsupported update channel")
    );
    app.update(&server, "--channel main", 0);
    assert_eq!(fs::read_to_string(app.channel())?, "main\n");
    Ok(())
}

#[test]
fn update_requires_a_secure_release_url_and_an_absolute_config_directory() -> Result<()> {
    let app = Installation::new()?;
    let remote = checked(
        app.command("http://example.com/releases")
            .args(["update", "--check"]),
        1,
    );
    assert!(remote.stderr_text().contains("must use https://"));
    let home = app.temp.path().join("home");
    fs::create_dir(&home)?;
    let server = Release::old_build().serve()?;
    for xdg in [None, Some("relative/path")] {
        let path = home.join(".config/overgit/update-channel");
        let mut cmd = app.command(&server.base_url);
        cmd.env("HOME", &home).env_remove("XDG_CONFIG_HOME");
        if let Some(dir) = xdg {
            cmd.env("XDG_CONFIG_HOME", dir);
        }
        checked(cmd.args(["update", "--channel", "main"]), 0);
        assert_eq!(fs::read_to_string(&path)?, "main\n");
        fs::remove_file(path)?;
    }
    Ok(())
}
