use crate::{
    git,
    model::{
        Kind, MANIFEST, Manifest, Snapshot, WorkingFiles, parents, path_identity, validate_path,
    },
};
use anyhow::{Context as _, Result, bail, ensure};
use once_cell::unsync::OnceCell;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::{OsStr, OsString},
    fmt::Write as _,
    fs::{self, File},
    io::Write as _,
    os::unix::{
        ffi::{OsStrExt as _, OsStringExt as _},
        fs::{PermissionsExt as _, symlink},
    },
    path::{Component, Path, PathBuf},
    process::Command,
    rc::Rc,
    time::{SystemTime, UNIX_EPOCH},
};

pub const OVERLAY_GIT_DIR: &str = ".overgit/gitdir";
pub const LEGACY_OVERLAY_GIT_DIR: &str = ".overgit/.git";

#[derive(Clone, Debug)]
pub(crate) enum ConfigEntry {
    Missing,
    Flag,
    Value(Vec<u8>),
}

type ConfigMap = HashMap<Vec<u8>, ConfigEntry>;

#[derive(Default, Debug)]
enum CachedRows {
    #[default]
    Unparsed,
    Malformed,
    Indexed(BTreeMap<Vec<u8>, usize>),
}

#[derive(Default, Debug)]
struct RepoCache {
    metadata_verified: bool,
    overlay_verified: bool,
    idle_verified: bool,
    config: [Option<ConfigMap>; 2],
    in_repo_attributes_file: Option<bool>,
    base_index: Option<Rc<Vec<u8>>>,
    base_index_rows: CachedRows,
}

enum FastHead {
    Symbolic {
        ref_name: String,
        oid: Option<String>,
    },
    Detached(String),
}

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
    cache: Rc<RefCell<RepoCache>>,
    pub(crate) inspection: Option<Rc<crate::inspection::ReadCache>>,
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
            cache: Rc::new(RefCell::new(RepoCache::default())),
            inspection: None,
        };
        repo.metadata_safe()?;
        Ok(repo)
    }
    pub(crate) fn invalidate_base(&self) {
        let mut cache = self.cache.borrow_mut();
        cache.metadata_verified = false;
        cache.idle_verified = false;
        cache.config[0] = None;
        cache.in_repo_attributes_file = None;
        cache.base_index = None;
        cache.base_index_rows = CachedRows::Unparsed;
    }
    pub(crate) fn invalidate_overlay_index(&self) {
        self.cache.borrow_mut().metadata_verified = false;
        if let Some(inspection) = &self.inspection {
            inspection.invalidate_overlay_index();
        }
    }
    pub(crate) fn invalidate_overlay(&self) {
        {
            let mut cache = self.cache.borrow_mut();
            cache.metadata_verified = false;
            cache.overlay_verified = false;
            cache.config[1] = None;
        }
        if let Some(inspection) = &self.inspection {
            inspection.invalidate_overlay_index();
        }
    }
    pub(crate) fn invalidate_all(&self) {
        self.invalidate_base();
        self.invalidate_overlay();
    }
    pub(crate) fn cached_base_index(&self) -> Result<Rc<Vec<u8>>> {
        if let Some(bytes) = self.cache.borrow().base_index.as_ref() {
            return Ok(Rc::clone(bytes));
        }
        let bytes = Rc::new(git::checked(
            self.base_cmd().args(["ls-files", "--stage", "-z"]),
            None,
        )?);
        let mut cache = self.cache.borrow_mut();
        cache.base_index = Some(Rc::clone(&bytes));
        cache.base_index_rows = CachedRows::Unparsed;
        Ok(bytes)
    }
    pub(crate) fn cached_base_index_rows<'a>(&self, bytes: &'a [u8], path: &str) -> &'a [u8] {
        let mut cache = self.cache.borrow_mut();
        let matches_cached = cache
            .base_index
            .as_ref()
            .is_some_and(|cached| cached.as_ptr() == bytes.as_ptr() && cached.len() == bytes.len());
        if !matches_cached {
            return bytes;
        }
        if matches!(cache.base_index_rows, CachedRows::Unparsed) {
            let mut parsed = BTreeMap::new();
            let mut valid = true;
            for record in git::records(bytes) {
                let Ok((_, name)) = git::fields(record, "invalid index record") else {
                    valid = false;
                    break;
                };
                let start = record.as_ptr() as usize - bytes.as_ptr() as usize;
                parsed.entry(name.to_vec()).or_insert(start);
            }
            cache.base_index_rows = if valid {
                CachedRows::Indexed(parsed)
            } else {
                CachedRows::Malformed
            };
        }
        // Preserve the original scan's error ordering on malformed listings.
        match &cache.base_index_rows {
            CachedRows::Indexed(rows) => rows
                .get(path.as_bytes())
                .map_or(&[][..], |&start| &bytes[start..]),
            CachedRows::Unparsed | CachedRows::Malformed => bytes,
        }
    }
    fn load_config(&self, overlay: bool) -> Result<()> {
        let idx = usize::from(overlay);
        if self.cache.borrow().config[idx].is_some() {
            return Ok(());
        }
        let output = git::output(
            self.command(overlay).args(["config", "--null", "--list"]),
            None,
        )?;
        git::check(&output)?;
        let mut map = HashMap::new();
        for record in output
            .stdout
            .split(|&byte| byte == 0)
            .filter(|record| !record.is_empty())
        {
            match record.iter().position(|&byte| byte == b'\n') {
                Some(pos) => {
                    map.insert(
                        record[..pos].to_vec(),
                        ConfigEntry::Value(record[pos + 1..].to_vec()),
                    );
                }
                None => {
                    map.insert(record.to_vec(), ConfigEntry::Flag);
                }
            }
        }
        self.cache.borrow_mut().config[idx] = Some(map);
        Ok(())
    }
    pub(crate) fn config_entry(&self, overlay: bool, key: &str) -> Result<ConfigEntry> {
        self.load_config(overlay)?;
        let normalized = normalize_config_key(key);
        let cache = self.cache.borrow();
        let map = cache.config[usize::from(overlay)]
            .as_ref()
            .context("missing cached Git config")?;
        Ok(map
            .get(normalized.as_bytes())
            .cloned()
            .unwrap_or(ConfigEntry::Missing))
    }
    pub(crate) fn config_get(&self, overlay: bool, key: &str) -> Result<Option<String>> {
        match self.config_entry(overlay, key)? {
            ConfigEntry::Missing => Ok(None),
            ConfigEntry::Flag => Ok(Some(String::new())),
            ConfigEntry::Value(bytes) => Ok(Some(String::from_utf8(bytes)?)),
        }
    }
    pub(crate) fn config_path(&self, overlay: bool, key: &str) -> Result<Option<String>> {
        match self.config_entry(overlay, key)? {
            ConfigEntry::Missing => Ok(None),
            ConfigEntry::Value(bytes)
                if !bytes.starts_with(b"~") && !bytes.starts_with(b"%(prefix)/") =>
            {
                Ok(Some(String::from_utf8(bytes)?))
            }
            ConfigEntry::Flag | ConfigEntry::Value(_) => {
                self.probe(overlay, &["config", "--path", "--get", key])
            }
        }
    }
    pub(crate) fn config_bool(&self, overlay: bool, key: &str) -> Result<Option<bool>> {
        match self.config_entry(overlay, key)? {
            ConfigEntry::Missing => Ok(None),
            ConfigEntry::Flag => Ok(Some(true)),
            ConfigEntry::Value(bytes) => match std::str::from_utf8(&bytes) {
                Ok(text)
                    if text.eq_ignore_ascii_case("true")
                        || text.eq_ignore_ascii_case("yes")
                        || text.eq_ignore_ascii_case("on")
                        || text == "1" =>
                {
                    Ok(Some(true))
                }
                Ok(text)
                    if text.eq_ignore_ascii_case("false")
                        || text.eq_ignore_ascii_case("no")
                        || text.eq_ignore_ascii_case("off")
                        || text == "0"
                        || text.is_empty() =>
                {
                    Ok(Some(false))
                }
                _ => Ok(self
                    .probe(overlay, &["config", "--bool", key])?
                    .map(|val| val == "true")),
            },
        }
    }
    pub fn metadata_safe(&self) -> Result<()> {
        for relative in [
            ".git",
            ".overgit",
            OVERLAY_GIT_DIR,
            LEGACY_OVERLAY_GIT_DIR,
            ".overgit/local",
            MANIFEST,
        ] {
            ensure_not_symlink(&self.root.join(relative))?;
        }
        ensure_git_metadata(&self.common)?;
        if self.git_dir != self.common {
            ensure_git_metadata(&self.git_dir)?;
        }
        let base_gitfile = self.root.join(".git");
        if base_gitfile.is_file() {
            ensure_gitfile_metadata(&base_gitfile)?;
        }
        for relative in [OVERLAY_GIT_DIR, LEGACY_OVERLAY_GIT_DIR] {
            let path = self.root.join(relative);
            if path.exists() {
                ensure_gitfile_metadata(&path)?;
            }
        }
        if let Some(path) = self
            .config_path(false, "core.hooksPath")
            .context("cannot read base hooks path")?
        {
            ensure_not_symlink(&self.root.join(path))?;
        }
        ensure!(
            !self.cwd.starts_with(self.root.join(OVERLAY_GIT_DIR))
                && !self.cwd.starts_with(self.root.join(LEGACY_OVERLAY_GIT_DIR)),
            "refusing to run inside overlay Git metadata"
        );
        self.cache.borrow_mut().metadata_verified = true;
        Ok(())
    }
    pub fn overlay_dir(&self) -> PathBuf {
        let preferred = self.root.join(OVERLAY_GIT_DIR);
        if preferred.exists() {
            return preferred;
        }
        let legacy = self.root.join(LEGACY_OVERLAY_GIT_DIR);
        if legacy.exists() {
            return legacy;
        }
        preferred
    }
    pub fn has_overlay_at(root: &Path) -> Result<bool> {
        Ok(root.join(OVERLAY_GIT_DIR).try_exists()?
            || root.join(LEGACY_OVERLAY_GIT_DIR).try_exists()?)
    }
    pub fn uses_legacy_overlay_dir(&self) -> bool {
        !self.root.join(OVERLAY_GIT_DIR).exists() && self.root.join(LEGACY_OVERLAY_GIT_DIR).exists()
    }
    pub fn has_conflicting_overlay_dirs(&self) -> bool {
        self.root.join(OVERLAY_GIT_DIR).exists() && self.root.join(LEGACY_OVERLAY_GIT_DIR).exists()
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
        let overlay = self.overlay_dir();
        if matches!(
            optional(fs::symlink_metadata(&overlay))?,
            Some(meta) if meta.is_file()
        ) && let Ok(raw_git_dir) = self.overlay(["rev-parse", "--absolute-git-dir"])
        {
            let actual_git = PathBuf::from(git::text(raw_git_dir)?);
            let worktree_points_to_overgit =
                match self.probe(true, &["config", "--get", "core.worktree"]) {
                    Ok(None) => true,
                    Ok(Some(configured)) => {
                        actual_git.join(configured).canonicalize().ok().as_ref()
                            == Some(&self.root.join(".overgit"))
                    }
                    Err(_) => return Ok(false),
                };
            if worktree_points_to_overgit {
                let in_index = self.index_file(MANIFEST, true).ok().flatten().is_some();
                let in_head = git::output(
                    self.overlay_cmd()
                        .args(["cat-file", "-e", &format!("HEAD:{MANIFEST}")]),
                    None,
                )
                .is_ok_and(|out| out.status.success());
                if in_index || in_head {
                    return Ok(true);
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
        ensure!(
            self.overlay_dir().exists(),
            "no overlay; run overgit init or overgit clone"
        );
        if self.cache.borrow().overlay_verified {
            return Ok(());
        }
        self.overlay(["rev-parse", "--git-dir"])?;
        self.cache.borrow_mut().overlay_verified = true;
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
        repo.cache = Rc::new(RefCell::new(RepoCache::default()));
        repo
    }
    pub fn interactive_cmd(&self) -> Command {
        self.invalidate_all();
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
        let collected: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        let read_only = is_read_only_git_invocation(&collected);
        let result = git::run(&self.root, &collected);
        if !read_only {
            self.invalidate_base();
        }
        result
    }
    pub fn overlay(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Vec<u8>> {
        let collected: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        let kind = git_invocation_kind(&collected);
        let result = git::checked(self.overlay_cmd().args(&collected), None);
        match kind {
            GitInvocationKind::ReadOnly => {}
            GitInvocationKind::IndexOrObjectOnly => self.invalidate_overlay_index(),
            GitInvocationKind::Other => self.invalidate_overlay(),
        }
        result
    }
    pub fn probe(&self, overlay: bool, args: &[&str]) -> Result<Option<String>> {
        let output = git::output(self.command(overlay).args(args), None)?;
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        git::check(&output)?;
        Ok(Some(git::text(output.stdout)?))
    }
    fn resolve_overlay_dirs(&self) -> Option<(PathBuf, PathBuf)> {
        let overlay = self.overlay_dir();
        let meta = fs::symlink_metadata(&overlay).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        let git_dir = if meta.is_dir() {
            overlay
        } else if meta.is_file() {
            let target = read_gitfile_target(&overlay).ok()?;
            let target_meta = fs::symlink_metadata(&target).ok()?;
            if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
                return None;
            }
            target.canonicalize().ok()?
        } else {
            return None;
        };
        let common_file = git_dir.join("commondir");
        let common = match optional(fs::symlink_metadata(&common_file)).ok()? {
            None => git_dir.clone(),
            Some(cm) if cm.is_file() && !cm.file_type().is_symlink() => {
                let bytes = fs::read(&common_file).ok()?;
                let raw = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
                let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
                if raw.is_empty() {
                    return None;
                }
                let target = Path::new(OsStr::from_bytes(raw));
                let joined = if target.is_absolute() {
                    target.to_path_buf()
                } else {
                    git_dir.join(target)
                };
                let cm_target = fs::symlink_metadata(&joined).ok()?;
                if cm_target.file_type().is_symlink() || !cm_target.is_dir() {
                    return None;
                }
                joined.canonicalize().ok()?
            }
            Some(_) => return None,
        };
        let head_meta = fs::symlink_metadata(git_dir.join("HEAD")).ok()?;
        if head_meta.file_type().is_symlink() || !head_meta.is_file() {
            return None;
        }
        let obj_meta = fs::symlink_metadata(common.join("objects")).ok()?;
        if obj_meta.file_type().is_symlink() || !obj_meta.is_dir() {
            return None;
        }
        Some((git_dir, common))
    }
    fn resolve_head_fast(&self, overlay: bool) -> Option<FastHead> {
        let owned_overlay;
        let (git_dir, common) = if overlay {
            owned_overlay = self.resolve_overlay_dirs()?;
            (&owned_overlay.0, &owned_overlay.1)
        } else {
            (&self.git_dir, &self.common)
        };
        if common.join("reftable").exists() || git_dir.join("reftable").exists() {
            return None;
        }
        let head_path = git_dir.join("HEAD");
        let head_meta = fs::symlink_metadata(&head_path).ok()?;
        if head_meta.file_type().is_symlink() || !head_meta.is_file() {
            return None;
        }
        let raw = fs::read(&head_path).ok()?;
        let line = raw.strip_suffix(b"\n").unwrap_or(&raw);
        if line.contains(&b'\n') || line.contains(&b'\r') || line.contains(&0) {
            return None;
        }
        if let Some(target) = line.strip_prefix(b"ref: ") {
            let ref_name = std::str::from_utf8(target).ok()?;
            if !is_safe_ref_name(ref_name) {
                return None;
            }
            let oid = if ref_name.starts_with("refs/heads/") {
                read_loose_ref_oid(common, ref_name)
            } else {
                None
            };
            return Some(FastHead::Symbolic {
                ref_name: ref_name.to_owned(),
                oid,
            });
        }
        if is_valid_oid(line) {
            return Some(FastHead::Detached(
                std::str::from_utf8(line).ok()?.to_owned(),
            ));
        }
        None
    }
    pub fn branch(&self, overlay: bool, short: bool) -> Result<Option<String>> {
        if let Some(fast) = self.resolve_head_fast(overlay) {
            match fast {
                FastHead::Detached(_) => return Ok(None),
                FastHead::Symbolic { ref_name, .. } => {
                    if !short {
                        return Ok(Some(ref_name));
                    }
                    if let Some(short_name) = ref_name.strip_prefix("refs/heads/") {
                        return Ok(Some(short_name.to_owned()));
                    }
                }
            }
        }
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
        match name {
            "index" => {
                if overlay {
                    if let Some(index) = &self.overlay_index {
                        return Ok(index.clone());
                    }
                    if let Some((git_dir, _)) = self.resolve_overlay_dirs() {
                        return Ok(git_dir.join("index"));
                    }
                } else {
                    return Ok(self.git_dir.join("index"));
                }
            }
            "FETCH_HEAD" => {
                if overlay {
                    if let Some((git_dir, _)) = self.resolve_overlay_dirs() {
                        return Ok(git_dir.join("FETCH_HEAD"));
                    }
                } else {
                    return Ok(self.git_dir.join("FETCH_HEAD"));
                }
            }
            "hooks" => {
                if matches!(self.config_path(overlay, "core.hooksPath"), Ok(None)) {
                    if !overlay {
                        return Ok(self.common.join("hooks"));
                    }
                    if let Some((_, common)) = self.resolve_overlay_dirs() {
                        return Ok(common.join("hooks"));
                    }
                }
            }
            _ => {}
        }
        let args = ["rev-parse", "--path-format=absolute", "--git-path", name];
        Ok(git::text(git::checked(self.command(overlay).args(args), None)?)?.into())
    }
    pub(crate) fn overlay_git_dir(&self) -> Result<PathBuf> {
        if let Some((git_dir, _)) = self.resolve_overlay_dirs() {
            return Ok(git_dir);
        }
        Ok(git::text(self.overlay(["rev-parse", "--absolute-git-dir"])?)?.into())
    }
    pub fn overlay_common(&self) -> Result<PathBuf> {
        if let Some((_, common)) = self.resolve_overlay_dirs() {
            return Ok(common);
        }
        let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        Ok(git::text(self.overlay(args)?)?.into())
    }
    pub fn overlay_head(&self) -> Result<String> {
        if let Some(FastHead::Detached(oid) | FastHead::Symbolic { oid: Some(oid), .. }) =
            self.resolve_head_fast(true)
        {
            return Ok(oid);
        }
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
        if let Some(FastHead::Detached(oid) | FastHead::Symbolic { oid: Some(oid), .. }) =
            self.resolve_head_fast(overlay)
        {
            let mut bytes = oid.into_bytes();
            bytes.push(b'\n');
            return Ok(Some(bytes));
        }
        let args = ["rev-parse", "--verify", "--quiet", "HEAD"];
        let result = git::output(self.command(overlay).args(args), None)?;
        ensure!(
            result.status.success() || result.status.code() == Some(1),
            "{failure}"
        );
        Ok(result.status.success().then_some(result.stdout))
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
    pub fn passthrough(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<i32> {
        self.invalidate_all();
        Ok(self
            .interactive_cmd()
            .args(args)
            .status()?
            .code()
            .unwrap_or(1))
    }
    pub fn lock(&self) -> Result<File> {
        if !self.cache.borrow().metadata_verified {
            self.metadata_safe()?;
        }
        ensure_not_symlink(&self.common.join("overgit.lock"))?;
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.common.join("overgit.lock"))?;
        file.try_lock()
            .context("another overgit command holds the repository lock")?;
        Ok(file)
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
        if self.cache.borrow().idle_verified {
            return Ok(());
        }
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
        self.cache.borrow_mut().idle_verified = true;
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
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if self.is_broken_external_worktree().unwrap_or(false) {
                    bail!(
                        "cannot read {}: an external Git worktree tool appears to have checked out .overgit/ directly instead of mounting onto the base worktree; run overgit doctor",
                        path.display()
                    );
                }
                Err(error).with_context(|| {
                    format!("cannot read {}; run overgit doctor --fix", path.display())
                })
            }
            Err(error) => Err(error).with_context(|| {
                format!("cannot read {}; run overgit doctor --fix", path.display())
            }),
        }
    }
    pub fn save_manifest(&self, manifest: &Manifest) -> Result<()> {
        manifest.validate()?;
        let mut bytes = serde_json::to_vec_pretty(manifest)?;
        bytes.push(b'\n');
        let snapshot = Snapshot::regular(bytes);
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
        for relative in [
            ".git",
            ".overgit",
            OVERLAY_GIT_DIR,
            LEGACY_OVERLAY_GIT_DIR,
            ".overgit/local",
            MANIFEST,
        ] {
            ensure_not_symlink(&root.join(relative))?;
        }
        for relative in [OVERLAY_GIT_DIR, LEGACY_OVERLAY_GIT_DIR] {
            let path = root.join(relative);
            if path.exists() {
                ensure_gitfile_metadata(&path)?;
            }
        }
        let dot_git = root.join(".git");
        let same_common = if dot_git.is_file() {
            ensure_gitfile_metadata(&dot_git)?;
            let gitdir = read_gitfile_target(&dot_git)?;
            ensure_git_metadata(&gitdir)?;
            let common_file = gitdir.join("commondir");
            ensure_not_symlink(&common_file)?;
            if let Ok(bytes) = fs::read(&common_file) {
                let raw = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
                let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
                let resolved = gitdir.join(OsStr::from_bytes(raw));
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
    pub fn index_file(&self, path: &str, overlay: bool) -> Result<Option<(String, String)>> {
        let bytes = self.read_index(overlay, Some(path))?;
        for record in git::records(self.index_rows(&bytes, overlay, path)) {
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
        if !overlay && !self.base_head_exists()? {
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
        let bytes = if overlay {
            if !self.head_exists(true)? {
                return Ok(None);
            }
            self.head_tree_entry(path, true)?
        } else {
            self.base_tree_entry(path)?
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
    pub fn overlay_snapshots(
        &self,
        validate: bool,
    ) -> Result<impl Iterator<Item = Result<(String, Snapshot)>> + '_> {
        // Freeze the path, mode and object IDs in one listing. Stream blobs in a
        // single pipelined cat-file pass, falling back to live reads on any error.
        let index = self.index(true)?;
        Ok(crate::inspection::BlobStream::new(self, index, validate))
    }
    pub fn restore_objects(&self, original: &BTreeMap<String, Snapshot>) -> Result<()> {
        let payloads: Vec<&[u8]> = original
            .values()
            .map(|value| value.data.as_slice())
            .collect();
        self.store_blobs(&payloads)?;
        Ok(())
    }
    pub fn store_blob(&self, data: &[u8]) -> Result<Vec<u8>> {
        self.invalidate_overlay_index();
        git::checked(
            self.overlay_cmd().args(["hash-object", "-w", "--stdin"]),
            Some(data),
        )
    }
    fn has_in_repo_attributes_file(&self) -> bool {
        if let Some(cached) = self.cache.borrow().in_repo_attributes_file {
            return cached;
        }
        let Ok(attributes_file) = self.config_path(false, "core.attributesFile") else {
            return true;
        };
        let result = if let Some(configured) = attributes_file {
            let joined = self.root.join(&configured);
            let mut normalized = PathBuf::new();
            for component in joined.components() {
                match component {
                    Component::ParentDir => {
                        normalized.pop();
                    }
                    Component::CurDir => {}
                    other => normalized.push(other.as_os_str()),
                }
            }
            normalized.starts_with(&self.root)
                || joined
                    .canonicalize()
                    .is_ok_and(|resolved| resolved.starts_with(&self.root))
        } else {
            false
        };
        self.cache.borrow_mut().in_repo_attributes_file = Some(result);
        result
    }
    fn affects_base_attributes(&self, path: &str) -> bool {
        Path::new(path)
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.eq_ignore_ascii_case(".gitattributes"))
            || self.has_in_repo_attributes_file()
    }
    pub(crate) fn for_replacement_pass<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> std::borrow::Cow<'_, Self> {
        let mut count = 0_usize;
        for path in paths {
            count += 1;
            if Path::new(path)
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(".gitattributes"))
            {
                return std::borrow::Cow::Borrowed(self);
            }
        }
        if count <= 1 || self.has_in_repo_attributes_file() {
            return std::borrow::Cow::Borrowed(self);
        }
        std::borrow::Cow::Owned(self.for_inspection())
    }
    pub(crate) fn store_blobs(&self, payloads: &[&[u8]]) -> Result<Vec<String>> {
        const LARGE_BLOB_THRESHOLD: usize = 8 * 1024 * 1024;
        const TEMP_BATCH_BYTE_LIMIT: usize = 16 * 1024 * 1024;

        match payloads {
            [] => return Ok(Vec::new()),
            [single] => return Ok(vec![git::text(self.store_blob(single)?)?]),
            _ => {}
        }
        self.invalidate_overlay_index();
        let mut seen: HashMap<&[u8], usize> = HashMap::with_capacity(payloads.len());
        let mut unique: Vec<&[u8]> = Vec::new();
        let mut index_map = Vec::with_capacity(payloads.len());
        for &payload in payloads {
            let idx = *seen.entry(payload).or_insert_with(|| {
                let idx = unique.len();
                unique.push(payload);
                idx
            });
            index_map.push(idx);
        }
        let mut unique_oids = vec![String::new(); unique.len()];
        let mut small = Vec::new();
        for (idx, payload) in unique.into_iter().enumerate() {
            if payload.len() > LARGE_BLOB_THRESHOLD {
                unique_oids[idx] = git::text(self.store_blob(payload)?)?;
            } else {
                small.push((idx, payload));
            }
        }
        let mut cursor = 0;
        while cursor < small.len() {
            let mut batch_bytes = 0_usize;
            let mut end = cursor;
            while end < small.len() {
                let next_len = small[end].1.len();
                if end > cursor && batch_bytes.saturating_add(next_len) > TEMP_BATCH_BYTE_LIMIT {
                    break;
                }
                batch_bytes = batch_bytes.saturating_add(next_len);
                end += 1;
            }
            let chunk = &small[cursor..end];
            if let [(idx, payload)] = chunk {
                unique_oids[*idx] = git::text(self.store_blob(payload)?)?;
            } else {
                let dir = tempfile::tempdir()?;
                let mut stdin = String::new();
                for (i, (_, payload)) in chunk.iter().enumerate() {
                    fs::write(dir.path().join(i.to_string()), payload)?;
                    writeln!(stdin, "{i}")?;
                }
                let out = git::checked(
                    self.overlay_cmd().current_dir(dir.path()).args([
                        "hash-object",
                        "-w",
                        "--no-filters",
                        "--stdin-paths",
                    ]),
                    Some(stdin.as_bytes()),
                )?;
                let text = String::from_utf8(out)?;
                let chunk_oids: Vec<&str> = text.lines().collect();
                ensure!(
                    chunk_oids.len() == chunk.len(),
                    "unexpected hash-object output count"
                );
                for ((idx, _), oid) in chunk.iter().zip(chunk_oids) {
                    oid.clone_into(&mut unique_oids[*idx]);
                }
            }
            cursor = end;
        }
        Ok(index_map
            .into_iter()
            .map(|i| unique_oids[i].clone())
            .collect())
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
        match entries.as_slice() {
            [] => Ok(()),
            [(path, value)] => self.stage(path, value),
            _ => {
                let payloads: Vec<&[u8]> = entries
                    .iter()
                    .map(|(_, value)| value.data.as_slice())
                    .collect();
                let oids = self.store_blobs(&payloads)?;
                let mut info = Vec::new();
                for ((path, value), oid) in entries.into_iter().zip(oids) {
                    info.extend_from_slice(value.mode.as_bytes());
                    info.push(b' ');
                    info.extend_from_slice(oid.as_bytes());
                    info.push(b'\t');
                    info.extend_from_slice(path.as_bytes());
                    info.push(0);
                }
                git::checked(
                    self.overlay_cmd()
                        .args(["update-index", "-z", "--index-info"]),
                    Some(&info),
                )?;
                self.invalidate_overlay_index();
                Ok(())
            }
        }
    }
    pub(crate) fn restage_many<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a str, Option<&'a Snapshot>)>,
    ) -> Result<Vec<Option<Snapshot>>> {
        let entries: Vec<_> = entries.into_iter().collect();
        match entries.as_slice() {
            [] => return Ok(Vec::new()),
            [(path, value)] => return Ok(vec![self.restage(path, *value)?]),
            _ => {}
        }
        let mut planned = Vec::with_capacity(entries.len());
        let mut saved_results = Vec::with_capacity(entries.len());
        let has_replace_refs;
        {
            let reader = self.for_inspection();
            for (path, replacement) in &entries {
                let index_entry = reader.index_file(path, true)?;
                let saved = match &index_entry {
                    Some((mode, oid)) => Some(reader.blob(path, true, mode.clone(), oid)?),
                    None => None,
                };
                if let Some(value) = *replacement {
                    value.validate()?;
                }
                let unchanged_oid = match (*replacement, &saved, index_entry) {
                    (Some(value), Some(saved), Some((_, oid))) if value == saved => Some(oid),
                    _ => None,
                };
                planned.push((*path, *replacement, unchanged_oid));
                saved_results.push(saved);
            }
            has_replace_refs = planned.iter().any(|(_, _, oid)| oid.is_some())
                && (std::env::var_os("GIT_REPLACE_REF_BASE").is_some()
                    || !self
                        .overlay(["for-each-ref", "--count=1", "refs/replace/"])?
                        .is_empty());
        }
        let mut to_remove = Vec::new();
        let mut to_stage: Vec<(&str, &Snapshot, Option<String>)> = Vec::new();
        for (path, replacement, unchanged_oid) in planned {
            match replacement {
                None => {
                    to_remove.extend_from_slice(path.as_bytes());
                    to_remove.push(0);
                }
                Some(value) => {
                    let reusable_oid = if has_replace_refs {
                        None
                    } else {
                        unchanged_oid
                    };
                    to_stage.push((path, value, reusable_oid));
                }
            }
        }
        if !to_remove.is_empty() {
            git::checked(
                self.overlay_cmd()
                    .args(["update-index", "--force-remove", "-z", "--stdin"]),
                Some(&to_remove),
            )?;
            self.invalidate_overlay_index();
        }
        if !to_stage.is_empty() {
            if to_stage.iter().all(|(_, _, oid)| oid.is_none()) {
                self.stage_many(to_stage.into_iter().map(|(path, value, _)| (path, value)))?;
            } else {
                let mut need_hash_idx = Vec::new();
                let mut need_hash_payloads = Vec::new();
                for (i, (_, value, oid)) in to_stage.iter().enumerate() {
                    if oid.is_none() {
                        need_hash_idx.push(i);
                        need_hash_payloads.push(value.data.as_slice());
                    }
                }
                if !need_hash_payloads.is_empty() {
                    let oids = self.store_blobs(&need_hash_payloads)?;
                    for (i, oid) in need_hash_idx.into_iter().zip(oids) {
                        to_stage[i].2 = Some(oid);
                    }
                }
                let mut info = Vec::new();
                for (path, value, oid) in to_stage {
                    let oid = oid.context("missing staged object id")?;
                    info.extend_from_slice(value.mode.as_bytes());
                    info.push(b' ');
                    info.extend_from_slice(oid.as_bytes());
                    info.push(b'\t');
                    info.extend_from_slice(path.as_bytes());
                    info.push(0);
                }
                git::checked(
                    self.overlay_cmd()
                        .args(["update-index", "-z", "--index-info"]),
                    Some(&info),
                )?;
                self.invalidate_overlay_index();
            }
        }
        Ok(saved_results)
    }
    pub fn unstage_path(&self, path: &str) -> Result<()> {
        self.overlay(["update-index", "--force-remove", "--", path])?;
        Ok(())
    }
    pub(crate) fn unstage_many<'a>(&self, paths: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let paths: Vec<_> = paths.into_iter().collect();
        match paths.as_slice() {
            [] => Ok(()),
            [path] => self.unstage_path(path),
            _ => {
                let mut input = Vec::new();
                for path in paths {
                    input.extend_from_slice(path.as_bytes());
                    input.push(0);
                }
                git::checked(
                    self.overlay_cmd()
                        .args(["update-index", "--force-remove", "-z", "--stdin"]),
                    Some(&input),
                )?;
                self.invalidate_overlay_index();
                Ok(())
            }
        }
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
        let [no_assume, assume] = git::IndexFlags::ASSUME;
        let [no_skip, skip] = git::IndexFlags::SKIP;
        let options = [no_assume, assume, skip, no_skip];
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
        self.invalidate_base();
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
        Ok(self
            .base(["ls-files", "-v", "-z"])?
            .split(|byte| *byte == 0)
            .filter_map(|row| {
                std::str::from_utf8(row.strip_prefix(b"S ")?)
                    .ok()
                    .map(str::to_owned)
            })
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
        Ok(self
            .base([
                "diff",
                "--cached",
                "--ita-visible-in-index",
                "--no-renames",
                "--name-only",
                "-z",
            ])?
            .split(|byte| *byte == 0)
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
        self.replace_managed_with_head_policy(manifest, path, value, saved, force, true)
    }
    pub fn replace_managed_with_head_policy(
        &self,
        manifest: &Manifest,
        path: &str,
        value: Option<&Snapshot>,
        saved: Option<&Snapshot>,
        force: bool,
        trust_overlay_head: bool,
    ) -> Result<()> {
        self.replace_with_head_policy(path, value, saved, force, trust_overlay_head)?;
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
        self.replace_with_head_policy(path, value, saved, force, true)
    }
    pub(crate) fn restore_rollback_leaf(&self, path: &str, value: Option<&Snapshot>) -> Result<()> {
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
                bail!("non-file obstruction at {path:?}; remove it and retry");
            }
        }
        self.write_or_remove_leaf(path, &absolute, value)
    }
    fn replace_with_head_policy(
        &self,
        path: &str,
        value: Option<&Snapshot>,
        saved: Option<&Snapshot>,
        force: bool,
        trust_overlay_head: bool,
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
                ensure!(
                    force,
                    "directory obstruction at {path:?}; remove it or use --force to overwrite"
                );
                remove_obstruction(&absolute, meta.is_dir())?;
                if let Some(cache) = &self.inspection
                    && (meta.is_dir() || self.affects_base_attributes(path))
                {
                    cache.invalidate_base_attributes();
                }
            } else if let Some(current) = read_snapshot(&absolute)?
                && Some(&current) != value
                && !force
                && !self.is_clean_work(path, &current, saved, trust_overlay_head)?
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
            Some(value) => {
                write_snapshot(absolute, value)?;
                if let Some(cache) = &self.inspection
                    && self.affects_base_attributes(path)
                {
                    cache.invalidate_base_attributes();
                }
            }
            None => match fs::remove_file(absolute) {
                Ok(()) => {
                    if let Some(cache) = &self.inspection
                        && self.affects_base_attributes(path)
                    {
                        cache.invalidate_base_attributes();
                    }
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
        let name = entry.file_name();
        ensure!(
            name != OsStr::new(".git") && !name.eq_ignore_ascii_case(".git"),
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
    if objects.is_dir() {
        for entry in fs::read_dir(objects)? {
            ensure_not_symlink(&entry?.path())?;
        }
    }
    Ok(())
}
fn ensure_metadata_tree(directory: &Path) -> Result<()> {
    if !directory.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        ensure_not_symlink(&entry.path())?;
        if entry.file_type()?.is_dir() {
            ensure_metadata_tree(&entry.path())?;
        }
    }
    Ok(())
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

pub(crate) fn read_admin_gitdir(admin_gitdir: &Path) -> Result<PathBuf> {
    ensure_not_symlink(admin_gitdir)?;
    let meta = optional(fs::symlink_metadata(admin_gitdir))?
        .with_context(|| format!("missing worktree gitdir at {}", admin_gitdir.display()))?;
    ensure!(
        meta.is_file(),
        "expected regular worktree gitdir at {}",
        admin_gitdir.display()
    );
    let bytes = fs::read(admin_gitdir)?;
    let line = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    ensure!(
        !line.is_empty(),
        "empty worktree gitdir at {}",
        admin_gitdir.display()
    );
    let target = Path::new(OsStr::from_bytes(line));
    let resolved = if target.is_absolute() {
        target.to_path_buf()
    } else {
        admin_gitdir
            .parent()
            .context("worktree gitdir has no parent")?
            .join(target)
    };
    ensure_not_symlink(&resolved)?;
    let canonical = resolved.canonicalize()?;
    ensure_not_symlink(&canonical)?;
    Ok(canonical)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitInvocationKind {
    ReadOnly,
    IndexOrObjectOnly,
    Other,
}

fn git_invocation_kind(args: &[OsString]) -> GitInvocationKind {
    let mut iter = args.iter().map(OsString::as_os_str);
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str() else {
            return GitInvocationKind::Other;
        };
        if matches!(
            s,
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--super-prefix"
                | "--exec-path"
                | "--config-env"
        ) {
            if iter.next().is_none() {
                return GitInvocationKind::Other;
            }
            continue;
        }
        if matches!(
            s,
            "--no-pager"
                | "--bare"
                | "--no-replace-objects"
                | "--literal-pathspecs"
                | "--glob-pathspecs"
                | "--noglob-pathspecs"
                | "--icase-pathspecs"
                | "--no-optional-locks"
        ) || [
            "--git-dir=",
            "--work-tree=",
            "--namespace=",
            "--super-prefix=",
            "--exec-path=",
            "--config-env=",
        ]
        .iter()
        .any(|prefix| s.starts_with(prefix))
        {
            continue;
        }
        if s.starts_with('-') {
            return GitInvocationKind::Other;
        }
        return match s {
            "rev-parse" | "ls-files" | "ls-tree" | "cat-file" | "diff" | "status"
            | "for-each-ref" | "show-ref" | "merge-base" | "rev-list" | "show"
            | "check-ref-format" | "check-ignore" | "check-attr" | "fsck" => {
                GitInvocationKind::ReadOnly
            }
            "worktree" if iter.next().and_then(OsStr::to_str) == Some("list") => {
                GitInvocationKind::ReadOnly
            }
            "hash-object" | "update-index" | "write-tree" | "read-tree" | "commit-tree" => {
                GitInvocationKind::IndexOrObjectOnly
            }
            _ => GitInvocationKind::Other,
        };
    }
    GitInvocationKind::Other
}

fn is_read_only_git_invocation(args: &[OsString]) -> bool {
    matches!(git_invocation_kind(args), GitInvocationKind::ReadOnly)
}

fn normalize_config_key(key: &str) -> String {
    let Some(first_dot) = key.find('.') else {
        return key.to_ascii_lowercase();
    };
    let Some(last_dot) = key.rfind('.') else {
        return key.to_ascii_lowercase();
    };
    if first_dot == last_dot {
        return key.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(key.len());
    out.push_str(&key[..first_dot].to_ascii_lowercase());
    out.push_str(&key[first_dot..=last_dot]);
    out.push_str(&key[last_dot + 1..].to_ascii_lowercase());
    out
}

pub(crate) fn is_valid_oid(bytes: &[u8]) -> bool {
    matches!(bytes.len(), 40 | 64)
        && bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && bytes.iter().any(|b| *b != b'0')
}

fn is_safe_ref_name(name: &str) -> bool {
    let is_lock = |s: &str| {
        Path::new(s)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
    };
    if !name.starts_with("refs/") || name.ends_with('/') || is_lock(name) {
        return false;
    }
    for component in name.split('/') {
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.starts_with('.')
            || component.ends_with('.')
            || is_lock(component)
            || component.contains("..")
            || component.contains("@{")
            || component.bytes().any(|b| {
                b <= 0x20
                    || b == 0x7f
                    || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
            })
        {
            return false;
        }
    }
    true
}

fn read_loose_ref_oid(common: &Path, ref_name: &str) -> Option<String> {
    let mut current = common.to_path_buf();
    let components: Vec<&str> = ref_name.split('/').collect();
    for (idx, component) in components.iter().enumerate() {
        current.push(component);
        let meta = fs::symlink_metadata(&current).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        if idx + 1 < components.len() {
            if !meta.is_dir() {
                return None;
            }
        } else if !meta.is_file() {
            return None;
        }
    }
    let raw = fs::read(&current).ok()?;
    let line = raw.strip_suffix(b"\n").unwrap_or(&raw);
    if is_valid_oid(line) {
        std::str::from_utf8(line).ok().map(str::to_owned)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{GitInvocationKind, git_invocation_kind};
    use std::{ffi::OsString, os::unix::ffi::OsStringExt as _};

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn git_invocation_kind_classifies_commands_and_global_flags() {
        assert_eq!(
            git_invocation_kind(&args(&["symbolic-ref", "HEAD", "refs/heads/x"])),
            GitInvocationKind::Other
        );
        assert_eq!(
            git_invocation_kind(&args(&["symbolic-ref", "--quiet", "--short", "HEAD"])),
            GitInvocationKind::Other
        );
        assert_eq!(
            git_invocation_kind(&args(&["--git-dir", "foo", "status"])),
            GitInvocationKind::ReadOnly
        );
        assert_eq!(
            git_invocation_kind(&args(&[
                "--git-dir=foo",
                "--work-tree=bar",
                "--no-pager",
                "--no-optional-locks",
                "-c",
                "core.quotePath=false",
                "rev-parse",
                "HEAD",
            ])),
            GitInvocationKind::ReadOnly
        );
        assert_eq!(
            git_invocation_kind(&args(&["-x", "status"])),
            GitInvocationKind::Other
        );
        assert_eq!(
            git_invocation_kind(&args(&["--unknown-flag", "status"])),
            GitInvocationKind::Other
        );
        assert_eq!(
            git_invocation_kind(&args(&["--unknown=val", "status"])),
            GitInvocationKind::Other
        );
        assert_eq!(
            git_invocation_kind(&args(&["--git-dir"])),
            GitInvocationKind::Other
        );
        assert_eq!(
            git_invocation_kind(&[OsString::from_vec(vec![0xff]), OsString::from("status")]),
            GitInvocationKind::Other
        );
        assert_eq!(
            git_invocation_kind(&args(&["worktree", "list"])),
            GitInvocationKind::ReadOnly
        );
        assert_eq!(
            git_invocation_kind(&args(&["worktree", "remove", "wt"])),
            GitInvocationKind::Other
        );
        assert_eq!(
            git_invocation_kind(&args(&["hash-object", "-w", "--stdin"])),
            GitInvocationKind::IndexOrObjectOnly
        );
        assert_eq!(
            git_invocation_kind(&args(&["update-index", "--add", "f"])),
            GitInvocationKind::IndexOrObjectOnly
        );
        assert_eq!(
            git_invocation_kind(&args(&["commit", "-m", "msg"])),
            GitInvocationKind::Other
        );
        assert_eq!(
            git_invocation_kind(&args(&["config", "core.bare", "false"])),
            GitInvocationKind::Other
        );
    }
}
