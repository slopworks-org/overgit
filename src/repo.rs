use crate::{
    git,
    model::{
        Kind, MANIFEST, Manifest, Snapshot, WorkingFiles, parents, path_identity, validate_path,
    },
};
use anyhow::{Context as _, Result, bail, ensure};
use once_cell::unsync::OnceCell;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File, TryLockError},
    io::Write as _,
    os::unix::{
        ffi::{OsStrExt as _, OsStringExt as _},
        fs::{PermissionsExt as _, symlink},
    },
    path::{Component, Path, PathBuf},
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const OVERLAY_GIT_DIR: &str = ".overgit/gitdir";
pub const LOCK_OWNER_ENV: &str = "OVERGIT_LOCK_COMMON";

const DEFAULT_LOCK_TIMEOUT_MS: u64 = 30_000;
const INITIAL_LOCK_POLL_MS: u64 = 10;
const MAX_LOCK_POLL_MS: u64 = 100;

#[derive(Clone, Debug)]
pub struct Repo {
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub git_dir: PathBuf,
    pub common: PathBuf,
    overlay_index: Option<PathBuf>,
    gitlink_paths: OnceCell<BTreeSet<String>>,
    folded_gitlinks: OnceCell<BTreeSet<PathBuf>>,
    base_spellings: OnceCell<BTreeMap<String, BTreeSet<String>>>,
    // File slots that are directories in the other layout of this operation.
    file_directories: BTreeSet<String>,
}

impl Repo {
    pub fn discover(cwd: &Path) -> Result<Self> {
        let cwd = cwd.canonicalize()?;
        // Discover the base even when invoked from the nested overlay.
        let probe = cwd
            .ancestors()
            .find(|p| p.file_name().is_some_and(|n| n == ".overgit"))
            .and_then(Path::parent)
            .unwrap_or(&cwd);
        let discovery = git::output(
            git::command(probe).args([
                "rev-parse",
                "--is-inside-work-tree",
                "--show-toplevel",
                "--path-format=absolute",
                "--absolute-git-dir",
                "--git-common-dir",
            ]),
            None,
        )?;
        ensure!(
            !discovery.stdout.starts_with(b"false\n"),
            "not in a Git worktree"
        );
        git::check(&discovery)?;
        let raw = discovery
            .stdout
            .strip_suffix(b"\n")
            .unwrap_or(&discovery.stdout);
        let fields: Vec<_> = raw.split(|&b| b == b'\n').collect();
        let (root, git_dir, common) = if let [b"true", top, git_dir, common] = fields[..]
            && !top.is_empty()
            && !git_dir.is_empty()
            && !common.is_empty()
        {
            (
                PathBuf::from(String::from_utf8(top.to_vec())?).canonicalize()?,
                PathBuf::from(String::from_utf8(git_dir.to_vec())?),
                PathBuf::from(String::from_utf8(common.to_vec())?),
            )
        } else {
            // rev-parse cannot NUL-delimit paths. Preserve embedded newlines.
            ensure!(
                discovery.stdout.starts_with(b"true\n"),
                "not in a Git worktree"
            );
            let root = PathBuf::from(git::text(git::run(
                probe,
                ["rev-parse", "--show-toplevel"],
            )?)?)
            .canonicalize()?;
            let git_dir = PathBuf::from(git::text(git::run(
                &root,
                ["rev-parse", "--absolute-git-dir"],
            )?)?);
            let common = PathBuf::from(git::text(git::run(
                &root,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?)?);
            (root, git_dir, common)
        };
        ensure!(
            !cwd.starts_with(&git_dir),
            "refusing to run inside Git metadata"
        );
        Self::from_paths(root, cwd, git_dir, common)
    }
    fn from_paths(root: PathBuf, cwd: PathBuf, git_dir: PathBuf, common: PathBuf) -> Result<Self> {
        let repo = Self {
            root,
            cwd,
            git_dir,
            common,
            overlay_index: None,
            gitlink_paths: OnceCell::new(),
            folded_gitlinks: OnceCell::new(),
            base_spellings: OnceCell::new(),
            file_directories: BTreeSet::new(),
        };
        repo.metadata_safe()?;
        Ok(repo)
    }
    pub(crate) fn config_get(&self, overlay: bool, key: &str) -> Result<Option<String>> {
        self.probe(overlay, &["config", "--get", key])
    }
    pub(crate) fn config_path(&self, overlay: bool, key: &str) -> Result<Option<String>> {
        self.probe(overlay, &["config", "--path", "--get", key])
    }
    pub(crate) fn config_bool(&self, overlay: bool, key: &str) -> Result<Option<bool>> {
        Ok(self
            .probe(overlay, &["config", "--bool", key])?
            .map(|val| val == "true"))
    }
    pub fn metadata_safe(&self) -> Result<()> {
        ensure_worktree_links(&self.root)?;
        ensure_git_metadata(&self.common)?;
        if self.git_dir != self.common {
            ensure_git_metadata(&self.git_dir)?;
        }
        let base_gitfile = self.root.join(".git");
        if base_gitfile.is_file() {
            ensure_gitfile_metadata(&base_gitfile)?;
        }
        if let Some(path) = self
            .config_path(false, "core.hooksPath")
            .context("cannot read base hooks path")?
        {
            ensure_not_symlink(&self.root.join(path))?;
        }
        ensure!(
            !self.cwd.starts_with(self.root.join(OVERLAY_GIT_DIR)),
            "refusing to run inside overlay Git metadata"
        );
        Ok(())
    }
    pub fn overlay_dir(&self) -> PathBuf {
        self.root.join(OVERLAY_GIT_DIR)
    }
    pub fn has_overlay_at(root: &Path) -> Result<bool> {
        Ok(root.join(OVERLAY_GIT_DIR).try_exists()?)
    }
    pub fn is_broken_external_worktree(&self) -> Result<bool> {
        let manifest = self.root.join(MANIFEST);
        ensure_not_symlink(&manifest)?;
        if manifest.try_exists()? {
            return Ok(false);
        }
        let nested_dir = self.root.join(".overgit/.overgit");
        let nested_manifest = nested_dir.join("manifest.json");
        if matches!(
            optional(fs::symlink_metadata(&nested_dir))?,
            Some(meta) if meta.is_dir() && !meta.file_type().is_symlink()
        ) && matches!(
            optional(fs::symlink_metadata(&nested_manifest))?,
            Some(meta) if !meta.file_type().is_symlink()
        ) {
            return Ok(true);
        }
        for relative in [OVERLAY_GIT_DIR, ".overgit/.git"] {
            let overlay = self.root.join(relative);
            if matches!(
                optional(fs::symlink_metadata(&overlay))?,
                Some(meta) if meta.is_file()
            ) {
                ensure_gitfile_metadata(&overlay)?;
                let mut cmd = git::command(&self.root);
                cmd.env("GIT_DIR", &overlay)
                    .env("GIT_WORK_TREE", &self.root);
                if let Ok(raw_git_dir) =
                    git::checked(cmd.args(["rev-parse", "--absolute-git-dir"]), None)
                {
                    let actual_git = PathBuf::from(git::text(raw_git_dir)?);
                    let mut cfg_cmd = git::command(&self.root);
                    cfg_cmd
                        .env("GIT_DIR", &overlay)
                        .env("GIT_WORK_TREE", &self.root)
                        .args(["config", "--get", "core.worktree"]);
                    let out = git::output(&mut cfg_cmd, None)?;
                    let worktree_points_to_overgit = if out.status.code() == Some(1) {
                        true
                    } else if out.status.success() {
                        actual_git
                            .join(git::text(out.stdout)?)
                            .canonicalize()
                            .ok()
                            .as_ref()
                            == Some(&self.root.join(".overgit"))
                    } else {
                        return Ok(false);
                    };
                    if worktree_points_to_overgit {
                        let in_index = git::output(
                            git::command(&self.root)
                                .env("GIT_DIR", &overlay)
                                .env("GIT_WORK_TREE", &self.root)
                                .args(["ls-files", "--stage", "-z", "--", MANIFEST]),
                            None,
                        )
                        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty());
                        let in_head = git::output(
                            git::command(&self.root)
                                .env("GIT_DIR", &overlay)
                                .env("GIT_WORK_TREE", &self.root)
                                .args(["cat-file", "-e", &format!("HEAD:{MANIFEST}")]),
                            None,
                        )
                        .is_ok_and(|o| o.status.success());
                        if in_index || in_head {
                            return Ok(true);
                        }
                    }
                }
            }
        }
        Ok(false)
    }
    pub fn assert_no_external_worktree(&self) -> Result<()> {
        ensure!(
            !self.is_broken_external_worktree()?,
            "external Git worktree checked out .overgit/ directly instead of mounting onto {}; run overgit doctor for details",
            self.root.display()
        );
        Ok(())
    }
    pub fn local(&self, name: &str) -> PathBuf {
        self.root.join(".overgit/local").join(name)
    }
    pub fn detached(&self) -> bool {
        self.local("detached.json").exists()
    }
    pub fn require_overlay(&self) -> Result<()> {
        self.assert_no_external_worktree()?;
        ensure!(
            self.overlay_dir().exists(),
            "no overlay; run overgit init or overgit clone"
        );
        self.overlay(["rev-parse", "--git-dir"])?;
        Ok(())
    }
    pub fn base_cmd(&self) -> Command {
        git::command(&self.root)
    }
    pub fn overlay_cmd(&self) -> Command {
        let mut cmd = git::command(&self.root);
        cmd.env("GIT_DIR", self.overlay_dir())
            .env("GIT_WORK_TREE", &self.root);
        if let Some(index) = &self.overlay_index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd
    }
    pub fn with_overlay_index(&self, index: &Path) -> Self {
        let mut repo = self.clone();
        repo.overlay_index = Some(index.to_owned());
        repo
    }
    pub fn interactive_cmd(&self) -> Command {
        let mut command = git::scoped_command(&self.cwd);
        command
            .env("GIT_DIR", self.overlay_dir())
            .env("GIT_WORK_TREE", &self.root);
        command
    }
    pub fn command(&self, overlay: bool) -> Command {
        if overlay {
            self.overlay_cmd()
        } else {
            self.base_cmd()
        }
    }
    pub fn base(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Vec<u8>> {
        git::run(&self.root, args)
    }
    pub fn overlay(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Vec<u8>> {
        git::checked(self.overlay_cmd().args(args), None)
    }
    pub fn probe(&self, overlay: bool, args: &[&str]) -> Result<Option<String>> {
        let output = git::output(self.command(overlay).args(args), None)?;
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        git::check(&output)?;
        Ok(Some(git::text(output.stdout)?))
    }
    pub fn branch(&self, overlay: bool, short: bool) -> Result<Option<String>> {
        let mut args = vec!["symbolic-ref", "--quiet"];
        if short {
            args.push("--short");
        }
        args.push("HEAD");
        self.probe(overlay, &args)
    }
    pub fn index_path(&self, overlay: bool) -> Result<PathBuf> {
        self.git_path(overlay, "index")
    }
    pub fn git_path(&self, overlay: bool, name: &str) -> Result<PathBuf> {
        if overlay
            && name == "index"
            && let Some(index) = &self.overlay_index
        {
            return Ok(index.clone());
        }
        let args = ["rev-parse", "--path-format=absolute", "--git-path", name];
        Ok(git::text(git::checked(self.command(overlay).args(args), None)?)?.into())
    }
    pub(crate) fn overlay_git_dir(&self) -> Result<PathBuf> {
        Ok(git::text(self.overlay(["rev-parse", "--absolute-git-dir"])?)?.into())
    }
    pub fn overlay_common(&self) -> Result<PathBuf> {
        let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        Ok(git::text(self.overlay(args)?)?.into())
    }
    pub fn overlay_head(&self) -> Result<String> {
        git::text(self.overlay(["rev-parse", "HEAD"])?)
    }
    pub fn overlay_head_ref(&self) -> Result<String> {
        Ok(self.branch(true, false)?.unwrap_or_else(|| "HEAD".into()))
    }
    pub fn hold_overlay_head(&self) -> Result<git::RefTransaction> {
        let verify = self.head(true)?.map_or_else(
            || "verify HEAD\n".into(),
            |oid| format!("verify HEAD {oid}\n"),
        );
        let mut command = self.overlay_cmd();
        command.args(["-c", "core.hooksPath=/dev/null"]);
        git::RefTransaction::prepare(command, &verify)
    }
    pub(crate) fn head_bytes(&self, overlay: bool, failure: &str) -> Result<Option<Vec<u8>>> {
        let args = ["rev-parse", "--verify", "--quiet", "HEAD"];
        let result = git::output(self.command(overlay).args(args), None)?;
        ensure!(
            result.status.success() || result.status.code() == Some(1),
            "{failure}"
        );
        Ok(result.status.success().then_some(result.stdout))
    }
    pub(crate) fn head_exists(&self, overlay: bool) -> Result<bool> {
        let failure = if overlay {
            "cannot resolve overlay HEAD"
        } else {
            "cannot resolve base HEAD"
        };
        Ok(self.head_bytes(overlay, failure)?.is_some())
    }
    pub fn head(&self, overlay: bool) -> Result<Option<String>> {
        let failure = if overlay {
            "cannot read overlay HEAD"
        } else {
            "cannot read base HEAD"
        };
        self.head_bytes(overlay, failure)?
            .map(git::text)
            .transpose()
    }
    pub fn forward(&self, command: &str, args: &[String]) -> Result<i32> {
        self.passthrough(std::iter::once(command).chain(args.iter().map(String::as_str)))
    }
    pub fn forward_locked(&self, command: &str, args: &[String]) -> Result<i32> {
        self.passthrough_locked(std::iter::once(command).chain(args.iter().map(String::as_str)))
    }
    pub fn passthrough(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<i32> {
        self.run_interactive(args, false)
    }
    pub fn passthrough_locked(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> Result<i32> {
        self.run_interactive(args, true)
    }
    fn run_interactive(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        locked: bool,
    ) -> Result<i32> {
        let mut command = self.interactive_cmd();
        if locked {
            command.env(LOCK_OWNER_ENV, &self.common);
        }
        Ok(command.args(args).status()?.code().unwrap_or(1))
    }
    fn open_lock_file(&self) -> Result<(PathBuf, File)> {
        ensure_not_symlink(&self.common)?;
        let lock_path = self.common.join("overgit.lock");
        ensure_not_symlink(&lock_path)?;
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        Ok((lock_path, file))
    }
    fn holds_lock_for_common(&self) -> bool {
        let Some(owner) = std::env::var_os(LOCK_OWNER_ENV) else {
            return false;
        };
        let owner_path = Path::new(&owner);
        if owner_path == self.common {
            return true;
        }
        matches!(
            (owner_path.canonicalize(), self.common.canonicalize()),
            (Ok(a), Ok(b)) if a == b
        )
    }
    pub fn try_lock(&self) -> Result<File> {
        let (lock_path, file) = self.open_lock_file()?;
        file.try_lock()
            .context("another overgit command holds the repository lock")?;
        ensure_not_symlink(&lock_path)?;
        self.metadata_safe()?;
        Ok(file)
    }
    pub fn lock(&self) -> Result<File> {
        let (lock_path, file) = self.open_lock_file()?;
        match file.try_lock() {
            Ok(()) => {
                ensure_not_symlink(&lock_path)?;
                self.metadata_safe()?;
                return Ok(file);
            }
            Err(TryLockError::WouldBlock) => {}
            Err(error) => {
                return Err(error).context("another overgit command holds the repository lock");
            }
        }
        // Fail fast when a hook spawned while holding this repository's lock re-enters Overgit.
        if self.holds_lock_for_common() {
            return Err(TryLockError::WouldBlock)
                .context("another overgit command holds the repository lock");
        }
        let timeout_override = std::env::var("OVERGIT_TEST_LOCK_TIMEOUT_MS").ok();
        let timeout = Duration::from_millis(lock_timeout_ms(timeout_override.as_deref()));
        let start = Instant::now();
        let mut delay_ms = INITIAL_LOCK_POLL_MS;
        loop {
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                return Err(TryLockError::WouldBlock)
                    .context("another overgit command holds the repository lock");
            }
            let remaining = timeout.saturating_sub(elapsed);
            let sleep_for = Duration::from_millis(delay_ms).min(remaining);
            std::thread::sleep(sleep_for);
            match file.try_lock() {
                Ok(()) => {
                    ensure_not_symlink(&lock_path)?;
                    self.metadata_safe()?;
                    return Ok(file);
                }
                Err(TryLockError::WouldBlock) => {
                    delay_ms = delay_ms.saturating_mul(2).min(MAX_LOCK_POLL_MS);
                }
                Err(error) => {
                    return Err(error).context("another overgit command holds the repository lock");
                }
            }
        }
    }
    pub fn base_operation(&self) -> Result<Option<&'static str>> {
        for marker in [
            "MERGE_HEAD",
            "rebase-merge",
            "rebase-apply",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "BISECT_LOG",
            "sequencer",
        ] {
            if self.git_dir.join(marker).try_exists()? {
                return Ok(Some(marker));
            }
        }
        Ok((!self.base(["ls-files", "--unmerged", "-z"])?.is_empty()).then_some("unmerged index"))
    }
    pub fn assert_idle(&self) -> Result<()> {
        if let Some(marker) = self.base_operation()? {
            bail!("base operation in progress ({marker}); finish or abort it first");
        }
        let sparse = self
            .config_bool(false, "core.sparseCheckout")
            .context("cannot read sparse checkout configuration")?;
        ensure!(
            sparse != Some(true),
            "sparse checkout is unsupported; disable it first"
        );
        Ok(())
    }
    pub fn require_mounted(&self) -> Result<()> {
        self.assert_attached()?;
        self.assert_no_sync()?;
        self.assert_no_pull()
    }
    pub fn assert_attached(&self) -> Result<()> {
        ensure!(
            !self.detached(),
            "overlay is detached; run overgit attach first"
        );
        Ok(())
    }
    pub fn assert_no_sync(&self) -> Result<()> {
        if self.local("sync.json").exists() {
            ensure!(
                !crate::sync::is_interrupted(self),
                "sync was interrupted; run overgit sync --abort before retrying"
            );
            bail!(
                "sync in progress; resolve pending paths with overgit resolve, or run overgit sync --abort"
            );
        }
        Ok(())
    }
    pub fn assert_no_pull(&self) -> Result<()> {
        let state = self.local(crate::pull::PULL_STATE);
        let install = self.local(crate::pull::INSTALL_JOURNAL);
        ensure_not_symlink(&state)?;
        ensure_not_symlink(&install)?;
        ensure!(
            !state.try_exists()? && !install.try_exists()?,
            "pull in progress; resolve conflicts and run overgit pull --continue, or run overgit pull --abort"
        );
        Ok(())
    }
    pub fn manifest(&self) -> Result<Manifest> {
        let path = self.root.join(MANIFEST);
        match fs::read(&path) {
            Ok(bytes) => Manifest::parse(&bytes),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && self.is_broken_external_worktree().unwrap_or(false) =>
            {
                bail!(
                    "cannot read {}: an external Git worktree tool appears to have checked out .overgit/ directly instead of mounting onto the base worktree; run overgit doctor",
                    path.display()
                );
            }
            Err(error) => Err(error).with_context(|| {
                format!("cannot read {}; run overgit doctor --fix", path.display())
            }),
        }
    }
    pub fn save_manifest(&self, manifest: &Manifest) -> Result<()> {
        manifest.validate()?;
        let snapshot = Snapshot::regular(manifest.to_pretty_bytes()?);
        atomic_write(&self.root.join(MANIFEST), &snapshot.data)?;
        self.stage(MANIFEST, &snapshot)
    }
    pub fn validate_work(&self, work: &WorkingFiles) -> Result<()> {
        for (path, value) in work {
            self.validate_leaf(path)?;
            if let Some(value) = value {
                value.validate()?;
            }
        }
        Ok(())
    }

    pub fn excludes_match(&self, expected: &[u8]) -> bool {
        fs::read(self.common.join("info/exclude")).ok().as_deref() == Some(expected)
    }
    pub fn protect(&self, exclude: &[u8]) -> Result<()> {
        atomic_write(&self.common.join("info/exclude"), exclude)
    }
    pub fn paths(&self, inputs: &[PathBuf]) -> Result<Vec<String>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let files = self.managed_files(&self.manifest()?)?;
        let repo = self.with_layout(files.keys());
        inputs.iter().map(|input| repo.path(input)).collect()
    }
    pub fn relative_path(&self, input: &Path) -> Result<String> {
        let absolute = self.cwd.join(input);
        let mut normalized = PathBuf::new();
        for component in absolute.components() {
            if normalized.starts_with(&self.root)
                && normalized != self.root
                && let Ok(meta) = fs::symlink_metadata(&normalized)
            {
                ensure!(
                    !meta.file_type().is_symlink(),
                    "symlink parent {}",
                    normalized.display()
                );
            }
            match component {
                Component::ParentDir => {
                    ensure!(normalized.pop(), "path escapes root");
                }
                Component::CurDir => {}
                other => normalized.push(other.as_os_str()),
            }
        }
        let relative = normalized
            .strip_prefix(&self.root)
            .context("path is outside the base repository")?;
        Ok(relative
            .to_str()
            .context("non-UTF-8 paths are unsupported")?
            .to_owned())
    }
    pub fn path(&self, input: &Path) -> Result<String> {
        // A logical descendant of a replacement file has no on-disk leaf.
        // Only accept its literal spelling, without traversing that file.
        if !self.file_directories.is_empty()
            && !input.components().any(|c| c == Component::ParentDir)
            && let Ok(relative) = self.cwd.join(input).strip_prefix(&self.root)
            && let Some(path) = relative.to_str()
            && self.masked_leaf(path)?
        {
            return Ok(path.to_owned());
        }
        let relative = self.relative_path(input)?;
        self.safe_path(&relative)?;
        Ok(relative)
    }
    pub fn safe_path(&self, path: &str) -> Result<PathBuf> {
        validate_path(path)?;
        self.assert_base_spelling(path)?;
        let absolute = self.root.join(path);
        for dir in absolute
            .ancestors()
            .skip(1)
            .take_while(|dir| *dir != self.root)
        {
            if let Ok(meta) = fs::symlink_metadata(dir) {
                ensure!(
                    meta.is_dir() && !meta.file_type().is_symlink(),
                    "unsafe parent {}",
                    dir.display()
                );
            }
            ensure!(
                !dir.join(".git").exists(),
                "nested repositories and submodules are unsupported at {}",
                dir.display()
            );
        }
        // Unpopulated gitlinks still need checking. Decode only gitlink names, not
        // unrelated filenames in the base's raw index, and read this once per command.
        let links = self.gitlinks()?;
        if !links.is_empty() {
            let folded = self.folded_gitlinks.get_or_init(|| {
                links
                    .iter()
                    .map(|p| PathBuf::from(path_identity(p)))
                    .collect()
            });
            let identity = path_identity(path);
            ensure!(
                !Path::new(&identity).ancestors().any(|p| folded.contains(p)),
                "submodules cannot be overlaid at {path:?}"
            );
        }
        Ok(absolute)
    }
    fn assert_base_spelling(&self, path: &str) -> Result<()> {
        let spellings = self.base_spellings.get_or_try_init(|| -> Result<_> {
            let mut spellings: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for tracked in self.index(false)?.into_keys() {
                spellings
                    .entry(path_identity(&tracked))
                    .or_default()
                    .insert(tracked);
            }
            Ok(spellings)
        })?;
        if let Some(aliases) = spellings.get(&path_identity(path)) {
            ensure!(
                aliases.iter().all(|alias| alias == path),
                "ambiguous path {path:?}; use the exact base index spelling {aliases:?}"
            );
        }
        Ok(())
    }
    pub fn gitlinks(&self) -> Result<&BTreeSet<String>> {
        self.gitlink_paths.get_or_try_init(|| {
            let bytes = self.read_index(false, None)?;
            let mut paths = BTreeSet::new();
            for record in git::records(&bytes).filter(|r| r.starts_with(b"160000 ")) {
                if let Ok(path) = str::from_utf8(git::fields(record, "invalid Git index record")?.1)
                {
                    paths.insert(path.to_owned());
                }
            }
            Ok(paths)
        })
    }
    pub fn index(&self, overlay: bool) -> Result<BTreeMap<String, (String, String)>> {
        let bytes = self.read_index(overlay, None)?;
        parse_index_bytes(&bytes, overlay)
    }
    pub(crate) fn sibling_base_index(
        &self,
        root: &Path,
    ) -> Result<BTreeMap<String, (String, String)>> {
        ensure_worktree_links(root)?;
        let dot_git = root.join(".git");
        let same_common = if dot_git.is_file() {
            ensure_gitfile_metadata(&dot_git)?;
            let gitdir = read_gitfile_target(&dot_git)?;
            ensure_git_metadata(&gitdir)?;
            if let Some(resolved) = read_commondir(&gitdir)? {
                ensure_git_metadata(&resolved)?;
                same_existing_path(&resolved, &self.common).unwrap_or(false)
            } else {
                false
            }
        } else if dot_git.is_dir() {
            ensure_git_metadata(&dot_git)?;
            same_existing_path(&dot_git, &self.common).unwrap_or(false)
        } else {
            bail!("missing or invalid .git at {}", root.display());
        };
        if !same_common {
            return Self::discover(root)?.index(false);
        }
        let bytes = git::run(root, ["ls-files", "--stage", "-z"])?;
        parse_index_bytes(&bytes, false)
    }
    fn read_index(&self, overlay: bool, path: Option<&str>) -> Result<Vec<u8>> {
        let mut cmd = self.command(overlay);
        cmd.args(["ls-files", "--stage", "-z"]);
        if let Some(path) = path {
            cmd.args(["--", path]);
        }
        git::checked(&mut cmd, None)
    }
    pub fn index_file(&self, path: &str, overlay: bool) -> Result<Option<(String, String)>> {
        let bytes = self.read_index(overlay, Some(path))?;
        for record in git::records(&bytes) {
            let (header, raw) = git::fields(record, "invalid Git index record")?;
            if raw == path.as_bytes() {
                let (mode, oid, stage) = index_header(header)?;
                ensure!(
                    stage == Some("0"),
                    "unmerged index at {path:?}; finish the Git operation first"
                );
                return Ok(Some((mode.into(), oid.into())));
            }
        }
        Ok(None)
    }
    /// Expand opaque directory and pattern masks against this worktree's index,
    /// including new base files. Git paths outside masks may contain arbitrary bytes.
    pub fn managed_files(&self, manifest: &Manifest) -> Result<BTreeMap<String, Kind>> {
        let mut files: BTreeMap<_, _> = manifest
            .entries
            .iter()
            .map(|(path, entry)| (path.clone(), entry.kind))
            .collect();
        if !manifest.has_masks() {
            return Ok(files);
        }
        let mut directories = BTreeMap::new();
        let mut mask_parents = BTreeMap::new();
        for dir in &manifest.opaque {
            directories.insert(path_identity(dir), dir);
            mask_parents.extend(parents(dir).map(|p| (path_identity(p), None)));
        }
        let index = self.read_index(false, None)?;
        for row in git::records(&index) {
            let (header, raw) = git::fields(row, "invalid base index record")?;
            let path = String::from_utf8_lossy(raw);
            if let Some(ancestor) = mask_parents.get_mut(&path_identity(&path)) {
                ensure!(header.ends_with(b" 0"), "unmerged base index at {path:?}");
                *ancestor = Some(
                    std::str::from_utf8(raw)
                        .context("non-UTF-8 base path above an opaque directory")?,
                );
            }
            let mut matched = false;
            for parent in parents(&path).chain([path.as_ref()]) {
                if let Some(dir) = directories.get(&path_identity(parent)) {
                    ensure!(
                        *dir == parent,
                        "ambiguous base path {path:?} under opaque directory {dir:?}"
                    );
                    matched = true;
                    break;
                }
            }
            if !matched && manifest.matching_pattern(&path).is_some() {
                matched = true;
            }
            if matched {
                let path = std::str::from_utf8(raw)
                    .context("non-UTF-8 base path matched by overlay mask")?;
                validate_path(path)?;
                ensure!(header.ends_with(b" 0"), "unmerged base index at {path:?}");
                ensure!(
                    !header.starts_with(b"160000 "),
                    "submodules are unsupported at {path:?}"
                );
                files.entry(path.to_owned()).or_insert(Kind::Delete);
            }
        }
        for dir in &manifest.opaque {
            if let Some(parent) = parents(dir).find_map(|p| mask_parents[&path_identity(p)]) {
                // A base file has no leaves beneath it to hide. A replacement
                // would require writing through that file, so reject it.
                ensure!(
                    Path::new(dir).starts_with(parent)
                        && !manifest
                            .entries
                            .keys()
                            .any(|p| Path::new(p).starts_with(dir)),
                    "base file {parent:?} collides with opaque directory {dir:?}"
                );
                self.safe_path(parent)?;
            } else {
                self.safe_path(dir)?;
            }
        }
        // A file can replace a directory in the other tree. Both names must use
        // the same spelling for the switch to work on case-insensitive filesystems.
        let mut leaves = BTreeMap::new();
        for path in files.keys() {
            ensure!(
                leaves.insert(path_identity(path), path).is_none(),
                "case or Unicode collision at {path:?} in masked layout"
            );
        }
        for path in files.keys() {
            for parent in parents(path) {
                if let Some(leaf) = leaves.get(&path_identity(parent)) {
                    ensure!(
                        *leaf == parent,
                        "ambiguous directory spelling at {path:?}; use {leaf:?}"
                    );
                }
            }
        }
        Ok(files)
    }

    pub fn with_layout<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a String>,
    ) -> std::borrow::Cow<'_, Self> {
        let paths: BTreeSet<_> = paths.into_iter().map(String::as_str).collect();
        let mut repo = std::borrow::Cow::Borrowed(self);
        for path in &paths {
            for parent in parents(path).filter(|p| paths.contains(p)) {
                if !repo.file_directories.contains(parent) {
                    repo.to_mut().file_directories.insert(parent.to_owned());
                }
            }
        }
        repo
    }

    pub fn file_or_directory(&self, path: &str) -> bool {
        self.file_directories.contains(path)
    }

    // An owned file or symlink can mask an entire base subtree. A lookup below
    // it has no working leaf. Never try to read through that parent.
    pub fn masked_leaf(&self, path: &str) -> Result<bool> {
        if self.file_directories.is_empty() {
            return Ok(false);
        }
        validate_path(path)?;
        for parent in parents(path).filter(|p| self.file_or_directory(p)) {
            if let Ok(meta) = fs::symlink_metadata(self.safe_path(parent)?)
                && (meta.is_file() || meta.is_symlink())
            {
                return Ok(true);
            }
        }
        if self.file_or_directory(path) {
            let absolute = self.safe_path(path)?;
            if fs::symlink_metadata(&absolute).is_ok_and(|m| m.is_dir()) {
                ensure!(
                    !absolute.join(".git").exists(),
                    "nested repository at {path:?}"
                );
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub fn validate_leaf(&self, path: &str) -> Result<()> {
        if !self.masked_leaf(path)? {
            self.safe_path(path)?;
        }
        Ok(())
    }
    pub fn prune_parents(&self, path: &str, root: &str) -> Result<()> {
        if self.masked_leaf(path)? {
            return Ok(());
        }
        for dir in parents(path)
            .rev()
            .take_while(|dir| dir.len() >= root.len())
        {
            match fs::remove_dir(self.safe_path(dir)?) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
    pub fn mounted_file(&self, path: &str, kind: Kind) -> Result<Option<Snapshot>> {
        if kind == Kind::Delete {
            Ok(None)
        } else {
            self.indexed(path, true)
        }
    }
    pub fn indexed(&self, path: &str, overlay: bool) -> Result<Option<Snapshot>> {
        let Some((mode, oid)) = self.index_file(path, overlay)? else {
            return Ok(None);
        };
        self.blob(path, overlay, mode, &oid).map(Some)
    }
    pub(crate) fn read_object(
        &self,
        path: &str,
        overlay: bool,
        mode: &str,
        oid: &str,
    ) -> Result<Vec<u8>> {
        let mut command = self.command(overlay);
        command.arg("cat-file");
        if overlay || mode == "120000" {
            command.arg("blob");
        } else {
            command.args(["--filters", &format!("--path={path}")]);
        }
        git::checked(command.arg(oid), None)
    }
    pub(crate) fn blob(
        &self,
        path: &str,
        overlay: bool,
        mode: String,
        oid: &str,
    ) -> Result<Snapshot> {
        ensure!(mode != "160000", "submodules are unsupported at {path:?}");
        let data = self.read_object(path, overlay, &mode, oid)?;
        Ok(Snapshot { mode, data })
    }
    pub fn tree_snapshot(&self, path: &str, overlay: bool) -> Result<Option<Snapshot>> {
        if !overlay && !self.head_exists(false)? {
            return self.indexed(path, false);
        }
        self.head_tree_snapshot(path, overlay, false)
    }
    pub fn committed_snapshot(&self, path: &str, overlay: bool) -> Result<Option<Snapshot>> {
        if !self.head_exists(overlay)? {
            return Ok(None);
        }
        self.head_tree_snapshot(path, overlay, true)
    }
    pub fn is_committed(&self, path: &str, value: &Snapshot) -> Result<bool> {
        Ok(
            self.committed_snapshot(path, false)?.as_ref() == Some(value)
                || self.committed_snapshot(path, true)?.as_ref() == Some(value),
        )
    }
    pub fn is_clean_work(
        &self,
        path: &str,
        current: &Snapshot,
        saved: Option<&Snapshot>,
        trust_overlay_head: bool,
    ) -> Result<bool> {
        if saved == Some(current) {
            return Ok(true);
        }
        if trust_overlay_head && self.indexed(path, true)?.as_ref() == Some(current) {
            return Ok(true);
        }
        if self.indexed(path, false)?.as_ref() == Some(current)
            || self.committed_snapshot(path, false)?.as_ref() == Some(current)
        {
            return Ok(true);
        }
        if trust_overlay_head && self.committed_snapshot(path, true)?.as_ref() == Some(current) {
            return Ok(true);
        }
        Ok(false)
    }
    fn head_tree_snapshot(
        &self,
        path: &str,
        overlay: bool,
        allow_non_blob: bool,
    ) -> Result<Option<Snapshot>> {
        let bytes = if overlay && !self.head_exists(true)? {
            return Ok(None);
        } else {
            git::checked(
                self.command(overlay)
                    .args(["ls-tree", "-z", "HEAD", "--", path]),
                None,
            )?
        };
        // Empty stdout is an absent base path. An empty record is malformed.
        ensure!(overlay || bytes.first() != Some(&0), "invalid tree record");
        let Some(record) = git::records(&bytes).next() else {
            return Ok(None);
        };
        let (invalid, missing_mode, missing_oid) = if overlay {
            (
                "invalid Git tree record",
                "missing tree mode",
                "missing tree oid",
            )
        } else {
            (
                "invalid tree record",
                "tree mode missing",
                "tree oid missing",
            )
        };
        let mut fields = str::from_utf8(git::fields(record, invalid)?.0)?.split_whitespace();
        let mode = fields.next().context(missing_mode)?;
        let kind = fields.next();
        if kind == Some("tree") && (overlay || allow_non_blob || self.file_or_directory(path)) {
            return Ok(None);
        }
        if kind != Some("blob") {
            if allow_non_blob {
                return Ok(None);
            }
            if overlay {
                bail!("not a blob at {path:?}");
            }
            bail!("base path {path:?} is not a file");
        }
        let oid = fields.next().context(missing_oid)?;
        let snapshot = self.blob(path, overlay, mode.into(), oid)?;
        snapshot.validate()?;
        Ok(Some(snapshot))
    }
    pub fn work(&self, path: &str) -> Result<Option<Snapshot>> {
        if self.masked_leaf(path)? {
            return Ok(None);
        }
        let absolute = self.safe_path(path)?;
        read_snapshot(&absolute)
    }
    pub(crate) fn is_obstruction(&self, path: &str) -> Result<bool> {
        let absolute = self.safe_path(path)?;
        Ok(optional(fs::symlink_metadata(&absolute))?
            .is_some_and(|m| m.is_dir() || (!m.is_file() && !m.file_type().is_symlink())))
    }
    pub(crate) fn work_or_obstruction(
        &self,
        path: &str,
        allow_obstruction: bool,
    ) -> Result<(Option<Snapshot>, bool)> {
        match self.work(path) {
            Ok(work) => Ok((work, false)),
            Err(error) if self.is_obstruction(path)? => {
                ensure!(
                    allow_obstruction,
                    "directory obstruction at {path:?}; remove it or use --force to overwrite"
                );
                Ok((None, true))
            }
            Err(error) => Err(error),
        }
    }
    pub fn overlay_snapshots(
        &self,
        validate: bool,
    ) -> Result<impl Iterator<Item = Result<(String, Snapshot)>> + '_> {
        let index = self.index(true)?;
        Ok(index.into_iter().map(move |(path, (mode, oid))| {
            let value = self.blob(&path, true, mode, &oid)?;
            if validate {
                value.validate()?;
            }
            Ok((path, value))
        }))
    }
    pub fn restore_objects(&self, original: &BTreeMap<String, Snapshot>) -> Result<()> {
        for value in original.values() {
            self.store_blob(&value.data)?;
        }
        Ok(())
    }
    pub fn store_blob(&self, data: &[u8]) -> Result<Vec<u8>> {
        git::checked(
            self.overlay_cmd().args(["hash-object", "-w", "--stdin"]),
            Some(data),
        )
    }
    pub fn restage(&self, path: &str, replacement: Option<&Snapshot>) -> Result<Option<Snapshot>> {
        let saved = self.indexed(path, true)?;
        match replacement {
            Some(value) => self.stage(path, value)?,
            None => self.unstage_path(path)?,
        }
        Ok(saved)
    }
    pub fn stage(&self, path: &str, value: &Snapshot) -> Result<()> {
        value.validate()?;
        let oid = git::text(self.store_blob(&value.data)?)?;
        self.overlay([
            "update-index",
            "--add",
            "--cacheinfo",
            &value.mode,
            &oid,
            path,
        ])?;
        Ok(())
    }
    pub(crate) fn stage_many<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a str, &'a Snapshot)>,
    ) -> Result<()> {
        let entries: Vec<_> = entries.into_iter().collect();
        for (_, value) in &entries {
            value.validate()?;
        }
        for (path, value) in entries {
            self.stage(path, value)?;
        }
        Ok(())
    }
    pub(crate) fn restage_many<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a str, Option<&'a Snapshot>)>,
    ) -> Result<Vec<Option<Snapshot>>> {
        entries
            .into_iter()
            .map(|(path, replacement)| self.restage(path, replacement))
            .collect()
    }
    pub fn unstage_path(&self, path: &str) -> Result<()> {
        self.overlay(["update-index", "--force-remove", "--", path])?;
        Ok(())
    }
    pub(crate) fn unstage_many<'a>(&self, paths: impl IntoIterator<Item = &'a str>) -> Result<()> {
        for path in paths {
            self.unstage_path(path)?;
        }
        Ok(())
    }
    pub fn flag_bytes(&self, index: Option<&Path>) -> Result<Vec<u8>> {
        let mut command = self.base_cmd();
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        git::checked(command.args(["ls-files", "-v", "-z"]), None)
    }
    pub fn set_base_flags<'a>(
        &self,
        updates: impl IntoIterator<Item = (&'a str, git::IndexFlags)>,
        guard: Option<&crate::mutation::GitIndexLock>,
    ) -> Result<()> {
        let wanted: BTreeMap<_, _> = updates.into_iter().collect();
        if wanted.is_empty() {
            return Ok(());
        }
        let flags = self.flag_bytes(None)?;
        let mut buckets: [Vec<u8>; 4] = Default::default();
        for (path, flag) in git::flag_records(&flags) {
            let Some(want) = wanted.get(path) else {
                continue;
            };
            let current = git::IndexFlags::from(flag);
            if current.assume != want.assume {
                let buf = &mut buckets[usize::from(want.assume)];
                buf.extend_from_slice(path.as_bytes());
                buf.push(0);
            }
            if current.skip != want.skip {
                let buf = &mut buckets[2 + usize::from(!want.skip)];
                buf.extend_from_slice(path.as_bytes());
                buf.push(0);
            }
        }
        let options = [
            "--no-assume-unchanged",
            "--assume-unchanged",
            "--skip-worktree",
            "--no-skip-worktree",
        ];
        if buckets.iter().all(Vec::is_empty) {
            return Ok(());
        }
        let scratch = guard
            .map(crate::mutation::GitIndexLock::copy_index)
            .transpose()?;
        for (option, input) in options.into_iter().zip(buckets) {
            if !input.is_empty() {
                let mut cmd = self.base_cmd();
                if let Some((file, _)) = &scratch {
                    cmd.env("GIT_INDEX_FILE", file.path());
                }
                git::checked(
                    cmd.args(["update-index", option, "-z", "--stdin"]),
                    Some(&input),
                )?;
            }
        }
        if let Some((file, target)) = scratch {
            file.persist(target)?;
        }
        Ok(())
    }
    pub fn skip_many<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
        hide: bool,
    ) -> Result<()> {
        let flags = git::IndexFlags {
            skip: hide,
            assume: false,
        };
        self.set_base_flags(paths.into_iter().map(|path| (path, flags)), None)
    }
    pub fn skip(&self, path: &str, hide: bool) -> Result<()> {
        self.skip_many([path], hide)
    }
    pub fn skipped(&self) -> Result<BTreeSet<String>> {
        let bytes = self.flag_bytes(None)?;
        Ok(git::flag_records(&bytes)
            .filter(|&(_, tag)| tag == b'S')
            .map(|(path, _)| path.to_owned())
            .collect())
    }
    pub fn assert_base_unstaged(&self, path: &str) -> Result<()> {
        let bytes = self.base([
            "diff",
            "--cached",
            "--ita-visible-in-index",
            "--no-renames",
            "--name-only",
            "-z",
            "--",
            path,
        ])?;
        ensure!(
            bytes.is_empty(),
            "base has staged changes at {path:?}; commit or unstage them first"
        );
        Ok(())
    }
    pub fn upstream_changes(&self, manifest: &Manifest, upstream: &str) -> Result<Vec<String>> {
        let bytes = self.base([
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            &format!("HEAD..{upstream}"),
        ])?;
        Ok(git::records(&bytes)
            .filter_map(|p| str::from_utf8(p).ok())
            .filter(|path| {
                manifest.entries.get(*path).map_or_else(
                    || manifest.is_masked(path),
                    |entry| entry.kind != Kind::Replace,
                )
            })
            .map(str::to_owned)
            .collect())
    }
    pub fn staged_masked_files(&self, manifest: &Manifest) -> Result<BTreeSet<String>> {
        if !manifest.has_masks() {
            return Ok(BTreeSet::new());
        }
        let bytes = self.base([
            "diff",
            "--cached",
            "--ita-visible-in-index",
            "--no-renames",
            "--name-only",
            "-z",
        ])?;
        Ok(git::records(&bytes)
            .filter_map(|p| std::str::from_utf8(p).ok())
            .filter(|p| !manifest.entries.contains_key(*p) && manifest.is_masked(p))
            .map(str::to_owned)
            .collect())
    }
    pub fn assert_patterns_unstaged<'a>(
        &self,
        manifest: &Manifest,
        patterns: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let patterns: Vec<_> = patterns.into_iter().collect();
        if patterns.is_empty() {
            return Ok(());
        }
        for path in self.staged_masked_files(manifest)? {
            ensure!(
                !patterns
                    .iter()
                    .any(|pattern| crate::model::matches_pattern(pattern, &path)),
                "base has staged changes at {path:?}; commit or unstage them first"
            );
        }
        Ok(())
    }
    pub fn staged_base_safe(&self, path: &str) -> Result<()> {
        self.assert_base_unstaged(path)?;
        let flags = self.base(["ls-files", "-v", "-z", "--", path])?;
        let owned = self
            .manifest()
            .is_ok_and(|manifest| manifest.manages_tracked(path));
        if let Some(flag) = flags.first() {
            ensure!(
                owned || (*flag != b'S' && !flag.is_ascii_lowercase()),
                "base index flags at {path:?} are unowned; clear them explicitly first"
            );
        }
        Ok(())
    }
    pub fn replace_managed(
        &self,
        manifest: &Manifest,
        path: &str,
        value: Option<&Snapshot>,
        saved: Option<&Snapshot>,
        force: bool,
    ) -> Result<()> {
        self.replace(path, value, saved, force)?;
        if value.is_none() {
            self.prune_masked(manifest, path)?;
        }
        Ok(())
    }
    pub fn prune_masked(&self, manifest: &Manifest, path: &str) -> Result<()> {
        if let Some(root) = manifest.opaque_directory(path) {
            self.prune_parents(path, root)?;
        }
        Ok(())
    }
    pub fn replace(
        &self,
        path: &str,
        value: Option<&Snapshot>,
        saved: Option<&Snapshot>,
        force: bool,
    ) -> Result<()> {
        self.replace_leaf(path, value, Some((saved, force)))
    }
    pub(crate) fn restore_rollback_leaf(&self, path: &str, value: Option<&Snapshot>) -> Result<()> {
        self.replace_leaf(path, value, None)
    }
    fn replace_leaf(
        &self,
        path: &str,
        value: Option<&Snapshot>,
        normal: Option<(Option<&Snapshot>, bool)>,
    ) -> Result<()> {
        if value.is_none() && self.masked_leaf(path)? {
            return Ok(());
        }
        let absolute = self.safe_path(path)?;
        if let Some(meta) = optional(fs::symlink_metadata(&absolute))? {
            if meta.is_dir() && self.file_or_directory(path) {
                fs::remove_dir(&absolute).with_context(|| {
                    format!("cannot replace directory {path:?}; move any remaining files first")
                })?;
            } else if meta.is_dir() || (!meta.is_file() && !meta.file_type().is_symlink()) {
                let Some((_, force)) = normal else {
                    bail!("non-file obstruction at {path:?}; remove it and retry");
                };
                ensure!(
                    force,
                    "directory obstruction at {path:?}; remove it or use --force to overwrite"
                );
                remove_obstruction(&absolute, meta.is_dir())?;
            } else if let Some((saved, force)) = normal
                && let Some(current) = read_snapshot(&absolute)?
                && Some(&current) != value
                && !force
                && !self.is_clean_work(path, &current, saved, true)?
            {
                bail!("uncommitted changes at {path:?}; commit them or use --force to overwrite");
            }
        }
        self.write_or_remove_leaf(path, &absolute, value)
    }
    fn write_or_remove_leaf(
        &self,
        path: &str,
        absolute: &Path,
        value: Option<&Snapshot>,
    ) -> Result<()> {
        match value {
            Some(value) => write_snapshot(absolute, value)?,
            None => match fs::remove_file(absolute) {
                Ok(()) => {
                    if let Some(root) = parents(path).find(|p| self.file_or_directory(p)) {
                        self.prune_parents(path, root)?;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            },
        }
        Ok(())
    }
}

fn check_no_nested_git(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        ensure!(
            !entry.file_name().eq_ignore_ascii_case(".git"),
            "refusing to remove nested Git repository inside {}",
            dir.display()
        );
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            check_no_nested_git(&path)?;
        }
    }
    Ok(())
}

fn ensure_worktree_links(root: &Path) -> Result<()> {
    for relative in [
        ".git",
        ".overgit",
        OVERLAY_GIT_DIR,
        ".overgit/local",
        MANIFEST,
    ] {
        ensure_not_symlink(&root.join(relative))?;
    }
    let overlay = root.join(OVERLAY_GIT_DIR);
    if overlay.exists() {
        ensure_gitfile_metadata(&overlay)?;
    }
    Ok(())
}

pub(crate) fn read_commondir(git_dir: &Path) -> Result<Option<PathBuf>> {
    let common_file = git_dir.join("commondir");
    ensure_not_symlink(&common_file)?;
    let Some(bytes) = optional_bytes(&common_file)? else {
        return Ok(None);
    };
    let raw = bytes.trim_ascii_end();
    if raw.is_empty() {
        return Ok(None);
    }
    let target = Path::new(OsStr::from_bytes(raw));
    Ok(Some(if target.is_absolute() {
        target.to_path_buf()
    } else {
        git_dir.join(target)
    }))
}

pub(crate) fn remove_obstruction(path: &Path, is_dir: bool) -> Result<()> {
    ensure_not_symlink(path)?;
    if is_dir {
        check_no_nested_git(path)?;
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn unix_seconds() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock precedes Unix epoch")?
        .as_secs())
}

pub fn leaf_metadata(root: &Path, path: &str) -> Result<Option<fs::Metadata>> {
    // A leaf below a regular file or symlink has no entry in this worktree.
    for component in parents(path).chain([path]) {
        match optional(fs::symlink_metadata(root.join(component)))? {
            Some(meta) if component == path => return Ok(Some(meta)),
            Some(meta) if meta.is_dir() => {}
            _ => return Ok(None),
        }
    }
    Ok(None)
}
pub fn ensure_not_symlink(path: &Path) -> Result<()> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut checked = PathBuf::new();
    for component in absolute.components() {
        checked.push(component.as_os_str());
        if let Some(metadata) = optional(fs::symlink_metadata(&checked))? {
            ensure!(
                !metadata.file_type().is_symlink() || trusted_platform_alias(&checked),
                "refusing symlink at {}",
                checked.display()
            );
        }
    }
    Ok(())
}
fn trusted_platform_alias(path: &Path) -> bool {
    cfg!(target_os = "macos") && matches!(path.to_str(), Some("/tmp" | "/var" | "/etc"))
}
fn ensure_gitfile_metadata(path: &Path) -> Result<()> {
    if path.is_dir() {
        return ensure_git_metadata(path);
    }
    if path.is_file()
        && let Ok(text) = fs::read_to_string(path)
        && let Some(target) = text.trim().strip_prefix("gitdir: ")
    {
        let directory = path.parent().context("gitfile has no parent")?.join(target);
        ensure_git_metadata(&directory)?;
        let common_file = directory.join("commondir");
        ensure_not_symlink(&common_file)?;
        if let Ok(common) = fs::read_to_string(common_file) {
            ensure_git_metadata(&directory.join(common.trim()))?;
        }
    }
    Ok(())
}
fn ensure_git_metadata(directory: &Path) -> Result<()> {
    ensure_not_symlink(directory)?;
    for relative in [
        "config",
        "config.worktree",
        "commondir",
        "gitdir",
        "index",
        "index.lock",
        "HEAD",
        "packed-refs",
        "overgit.lock",
        "info",
        "info/exclude",
        "hooks",
        "objects",
        "objects/info",
        "objects/info/alternates",
        "objects/pack",
        "refs",
        "logs",
    ] {
        ensure_not_symlink(&directory.join(relative))?;
    }
    for relative in ["refs", "logs"] {
        ensure_metadata_tree(&directory.join(relative))?;
    }
    let objects = directory.join("objects");
    if objects.is_dir()
        && let Some(entries) = optional(fs::read_dir(objects))?
    {
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            ensure_not_symlink(&entry.path())?;
        }
    }
    Ok(())
}
fn ensure_metadata_tree(directory: &Path) -> Result<()> {
    if !directory.is_dir() {
        return Ok(());
    }
    let Some(entries) = optional(fs::read_dir(directory))? else {
        return Ok(());
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let path = entry.path();
        ensure_not_symlink(&path)?;
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if file_type.is_dir() {
            ensure_metadata_tree(&path)?;
        }
    }
    Ok(())
}
fn lock_timeout_ms(override_val: Option<&str>) -> u64 {
    override_val
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_LOCK_TIMEOUT_MS)
}
pub(crate) fn read_gitfile_target(gitfile: &Path) -> Result<PathBuf> {
    ensure_not_symlink(gitfile)?;
    let meta = optional(fs::symlink_metadata(gitfile))?
        .with_context(|| format!("missing gitfile at {}", gitfile.display()))?;
    ensure!(
        meta.is_file(),
        "expected regular gitfile at {}",
        gitfile.display()
    );
    let bytes = fs::read(gitfile)?;
    let line = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let raw = line
        .strip_prefix(b"gitdir: ")
        .with_context(|| format!("invalid gitfile at {}", gitfile.display()))?;
    ensure!(
        !raw.is_empty(),
        "empty gitfile target at {}",
        gitfile.display()
    );
    let target = Path::new(OsStr::from_bytes(raw));
    let resolved = if target.is_absolute() {
        target.to_path_buf()
    } else {
        gitfile
            .parent()
            .context("gitfile has no parent")?
            .join(target)
    };
    ensure_not_symlink(&resolved)?;
    Ok(resolved)
}

pub(crate) fn same_existing_path(a: &Path, b: &Path) -> Result<bool> {
    ensure_not_symlink(a)?;
    ensure_not_symlink(b)?;
    Ok(a.canonicalize()? == b.canonicalize()?)
}

pub fn optional<T>(result: std::io::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
pub fn optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    optional(fs::read(path))
}
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
pub fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    atomic_write(path, &serde_json::to_vec(value)?)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    ensure_not_symlink(path)?;
    let parent = path.parent().context("file has no parent")?;
    fs::create_dir_all(parent)?;
    ensure_not_symlink(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}
pub fn read_snapshot(path: &Path) -> Result<Option<Snapshot>> {
    let Some(meta) = optional(fs::symlink_metadata(path))? else {
        return Ok(None);
    };
    if meta.file_type().is_symlink() {
        return Ok(Some(Snapshot {
            mode: "120000".into(),
            data: fs::read_link(path)?.as_os_str().as_bytes().to_vec(),
        }));
    }
    ensure!(
        meta.is_file(),
        "not a regular file or symlink at {}",
        path.display()
    );
    Ok(Some(Snapshot {
        mode: if meta.permissions().mode() & 0o111 != 0 {
            "100755"
        } else {
            "100644"
        }
        .into(),
        data: fs::read(path)?,
    }))
}
pub fn write_snapshot(path: &Path, value: &Snapshot) -> Result<()> {
    value.validate()?;
    let parent = path.parent().context("file has no parent")?;
    ensure_not_symlink(parent)?;
    fs::create_dir_all(parent)?;
    ensure_not_symlink(parent)?;
    if value.mode == "120000" {
        let temporary = tempfile::NamedTempFile::new_in(parent)?.into_temp_path();
        fs::remove_file(&temporary)?;
        symlink(std::ffi::OsString::from_vec(value.data.clone()), &temporary)?;
        fs::rename(&temporary, path)?;
    } else {
        // Atomic rename replaces a final-component symlink without following it.
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(&value.data)?;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(if value.mode == "100755" {
                0o755
            } else {
                0o644
            }))?;
        temporary.as_file().sync_all()?;
        temporary.persist(path)?;
    }
    Ok(())
}

fn parse_index_bytes(bytes: &[u8], overlay: bool) -> Result<BTreeMap<String, (String, String)>> {
    let mut result = BTreeMap::new();
    for record in git::records(bytes) {
        let (header, raw) = git::fields(record, "invalid Git index record")?;
        let (mode, oid, stage) = index_header(header)?;
        if stage.context("index stage missing")? != "0" {
            ensure!(
                !overlay,
                "unmerged overlay index; finish the Git operation first"
            );
            continue;
        }
        match str::from_utf8(raw) {
            Ok(path) => {
                result.insert(path.to_owned(), (mode.into(), oid.into()));
            }
            Err(error) if overlay => return Err(error.into()),
            Err(_) => {}
        }
    }
    Ok(result)
}

fn index_header(header: &[u8]) -> Result<(&str, &str, Option<&str>)> {
    let mut fields = str::from_utf8(header)?.split_whitespace();
    Ok((
        fields.next().context("index mode missing")?,
        fields.next().context("index oid missing")?,
        fields.next(),
    ))
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_LOCK_TIMEOUT_MS, lock_timeout_ms};

    #[test]
    fn lock_timeout_uses_default_or_valid_override() {
        assert_eq!(lock_timeout_ms(None), DEFAULT_LOCK_TIMEOUT_MS);
        assert_eq!(lock_timeout_ms(Some("150")), 150);
        assert_eq!(lock_timeout_ms(Some("0")), 0);
        assert_eq!(lock_timeout_ms(Some("")), DEFAULT_LOCK_TIMEOUT_MS);
        assert_eq!(lock_timeout_ms(Some("invalid")), DEFAULT_LOCK_TIMEOUT_MS);
        assert_eq!(lock_timeout_ms(Some("-1")), DEFAULT_LOCK_TIMEOUT_MS);
        assert_eq!(lock_timeout_ms(Some(&u64::MAX.to_string())), u64::MAX);
    }
}
