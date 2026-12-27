//! Git reads for diagnostics, batched snapshots, and bounded apply checks.
//!
//! Only scoped inspection readers opt into the command-local cache. Failed reads are not cached,
//! and filtered base blobs remain keyed by their exact path as well as object and mode.
use crate::{
    git,
    model::{Kind, Manifest, Snapshot},
    repo::{ConfigEntry, Repo},
};
use anyhow::{Context as _, Result, ensure};
use once_cell::unsync::OnceCell;
use sha2::{Digest as _, Sha256};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, btree_map},
    fmt,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Stdio},
    rc::Rc,
    thread::{self, JoinHandle},
};

type IndexRows = BTreeMap<Vec<u8>, usize>;
type TreeRecords = BTreeMap<Vec<u8>, Vec<u8>>;
type ObjectKey = (bool, String, String, String);

const BATCH_FORMAT: &str = "--batch=%(objecttype) %(objectsize)";

fn read_nul_record(reader: &mut BufReader<ChildStdout>) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let read = reader.read_until(0, &mut buf)?;
    ensure!(read > 0 && buf.pop() == Some(0), "incomplete Git record");
    Ok(buf)
}

fn read_batch_blob_frame(output: &mut BufReader<ChildStdout>) -> Result<Vec<u8>> {
    let mut header = String::new();
    output.read_line(&mut header)?;
    let header = header.strip_suffix('\n').context("incomplete Git header")?;
    let size = header
        .strip_prefix("blob ")
        .context("invalid Git blob header")?
        .parse::<usize>()?;
    let mut data = vec![0; size];
    output.read_exact(&mut data)?;
    let mut terminator = [1];
    output.read_exact(&mut terminator)?;
    ensure!(terminator == [b'\n'], "incomplete Git blob");
    Ok(data)
}

fn base_raw_batch_allowed(repo: &Repo) -> bool {
    let Ok(autocrlf) = repo.config_entry(false, "core.autocrlf") else {
        return false;
    };
    let Ok(eol) = repo.config_entry(false, "core.eol") else {
        return false;
    };
    let autocrlf_ok = match autocrlf {
        ConfigEntry::Missing => true,
        ConfigEntry::Flag => false,
        ConfigEntry::Value(value) => std::str::from_utf8(&value).is_ok_and(|text| {
            ["false", "0", "no", "off", "input"]
                .iter()
                .any(|allowed| text.eq_ignore_ascii_case(allowed))
        }),
    };
    let eol_ok = cfg!(unix)
        && match eol {
            ConfigEntry::Missing => true,
            ConfigEntry::Flag => false,
            ConfigEntry::Value(value) => std::str::from_utf8(&value).is_ok_and(|text| {
                ["lf", "native"]
                    .iter()
                    .any(|allowed| text.eq_ignore_ascii_case(allowed))
            }),
        };
    if !(autocrlf_ok && eol_ok) {
        return false;
    }
    // `git cat-file --filters` only reads on-disk `.gitattributes`, whereas
    // `git check-attr` falls back to the base index when a tracked
    // `.gitattributes` is missing or masked on disk. Require every tracked
    // `.gitattributes` to exist as a regular file on disk before trusting
    // `check-attr`.
    let Ok(index) = repo.read_index(false, None) else {
        return false;
    };
    for record in git::records(&index) {
        let Ok((_, raw)) = git::fields(record, "invalid index record") else {
            return false;
        };
        let base_name = raw.rsplit(|&byte| byte == b'/').next().unwrap_or(raw);
        if base_name.eq_ignore_ascii_case(b".gitattributes") {
            let Ok(path) = std::str::from_utf8(raw) else {
                return false;
            };
            if !crate::repo::leaf_metadata(&repo.root, path)
                .ok()
                .flatten()
                .is_some_and(|meta| meta.is_file())
            {
                return false;
            }
        }
    }
    true
}

struct AttrChecker {
    child: Child,
    stdin: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    dirty: bool,
}

impl AttrChecker {
    fn spawn(repo: &Repo) -> Result<Self> {
        let mut child = repo
            .base_cmd()
            .env("GIT_FLUSH", "1")
            .args([
                "check-attr",
                "-z",
                "--stdin",
                "filter",
                "ident",
                "eol",
                "working-tree-encoding",
                "--",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().context("missing Git check-attr stdin")?;
        let output = BufReader::new(
            child
                .stdout
                .take()
                .context("missing Git check-attr stdout")?,
        );
        Ok(Self {
            child,
            stdin: Some(stdin),
            output,
            dirty: false,
        })
    }

    fn needs_filter(&mut self, path: &str) -> Result<bool> {
        const ATTRS: [&[u8]; 4] = [b"filter", b"ident", b"eol", b"working-tree-encoding"];
        ensure!(!path.as_bytes().contains(&0), "path contains NUL byte");
        self.dirty = true;
        let stdin = self
            .stdin
            .as_mut()
            .context("missing Git check-attr stdin")?;
        stdin.write_all(path.as_bytes())?;
        stdin.write_all(&[0])?;
        stdin.flush()?;
        let mut needs_filter = false;
        for expected in ATTRS {
            let reported = read_nul_record(&mut self.output)?;
            let attr = read_nul_record(&mut self.output)?;
            let value = read_nul_record(&mut self.output)?;
            ensure!(
                reported == path.as_bytes() && attr == expected,
                "unexpected Git check-attr response"
            );
            let safe = match expected {
                b"eol" => matches!(value.as_slice(), b"unspecified" | b"unset" | b"lf"),
                _ => matches!(value.as_slice(), b"unspecified" | b"unset"),
            };
            needs_filter |= !safe;
        }
        self.dirty = false;
        Ok(needs_filter)
    }
}

impl Drop for AttrChecker {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.dirty {
            drop(self.child.kill());
        }
        drop(self.child.wait());
    }
}

struct BatchReader {
    child: Child,
    stdin: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    dirty: bool,
}

impl BatchReader {
    fn spawn(repo: &Repo, overlay: bool) -> Result<Self> {
        let mut child = repo
            .command(overlay)
            .args(["--no-lazy-fetch", "cat-file", BATCH_FORMAT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().context("missing Git cat-file stdin")?;
        let output = BufReader::new(child.stdout.take().context("missing Git cat-file stdout")?);
        Ok(Self {
            child,
            stdin: Some(stdin),
            output,
            dirty: false,
        })
    }

    fn read_blob(&mut self, oid: &str) -> Result<Vec<u8>> {
        ensure!(!oid.contains(['\n', '\r', '\0']), "invalid Git object id");
        self.dirty = true;
        let stdin = self.stdin.as_mut().context("missing Git cat-file stdin")?;
        writeln!(stdin, "{oid}")?;
        stdin.flush()?;
        let data = read_batch_blob_frame(&mut self.output)?;
        self.dirty = false;
        Ok(data)
    }
}

impl Drop for BatchReader {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.dirty {
            drop(self.child.kill());
        }
        drop(self.child.wait());
    }
}

#[derive(Default)]
enum CachedOverlayRows {
    #[default]
    Unparsed,
    Malformed,
    Indexed(IndexRows),
}

#[derive(Default)]
pub(crate) struct ReadCache {
    overlay_index: RefCell<Option<Rc<Vec<u8>>>>,
    overlay_rows: RefCell<CachedOverlayRows>,
    head_exists: [OnceCell<bool>; 2],
    trees: [OnceCell<TreeRecords>; 2],
    worktree_roots: OnceCell<Vec<PathBuf>>,
    objects: RefCell<BTreeMap<ObjectKey, Vec<u8>>>,
    object_bytes: Cell<usize>,
    base_raw_allowed: Cell<Option<bool>>,
    path_filters: RefCell<BTreeMap<String, bool>>,
    attr_checker: RefCell<Option<AttrChecker>>,
    batch_readers: [RefCell<Option<BatchReader>>; 2],
}

impl fmt::Debug for ReadCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadCache")
            .field("object_bytes", &self.object_bytes.get())
            .finish_non_exhaustive()
    }
}

impl ReadCache {
    fn base_needs_filters(&self, repo: &Repo, path: &str) -> bool {
        let raw_allowed = if let Some(allowed) = self.base_raw_allowed.get() {
            allowed
        } else {
            let allowed = base_raw_batch_allowed(repo);
            self.base_raw_allowed.set(Some(allowed));
            allowed
        };
        if !raw_allowed {
            return true;
        }
        if let Some(&cached) = self.path_filters.borrow().get(path) {
            return cached;
        }
        let mut checker_slot = self.attr_checker.borrow_mut();
        if checker_slot.is_none() {
            match AttrChecker::spawn(repo) {
                Ok(checker) => *checker_slot = Some(checker),
                Err(_) => return true,
            }
        }
        let result = checker_slot
            .as_mut()
            .map_or(Ok(true), |checker| checker.needs_filter(path));
        if let Ok(needs) = result {
            self.path_filters
                .borrow_mut()
                .insert(path.to_owned(), needs);
            needs
        } else {
            *checker_slot = None;
            true
        }
    }

    fn read_batch_blob(&self, repo: &Repo, overlay: bool, oid: &str) -> Result<Vec<u8>> {
        let mut slot = self.batch_readers[usize::from(overlay)].borrow_mut();
        if slot.is_none() {
            *slot = Some(BatchReader::spawn(repo, overlay)?);
        }
        slot.as_mut()
            .context("missing Git batch reader")?
            .read_blob(oid)
    }

    fn reset_batch_reader(&self, overlay: bool) {
        *self.batch_readers[usize::from(overlay)].borrow_mut() = None;
    }

    fn reset_batch_readers(&self) {
        self.reset_batch_reader(false);
        self.reset_batch_reader(true);
    }

    pub(crate) fn invalidate_overlay_index(&self) {
        *self.overlay_index.borrow_mut() = None;
        *self.overlay_rows.borrow_mut() = CachedOverlayRows::Unparsed;
        self.reset_batch_reader(true);
    }

    pub(crate) fn invalidate_base_attributes(&self) {
        self.base_raw_allowed.set(None);
        self.path_filters.borrow_mut().clear();
        *self.attr_checker.borrow_mut() = None;
        let mut evicted_bytes = 0_usize;
        self.objects
            .borrow_mut()
            .retain(|(overlay, filtered_path, _, _), data| {
                if !*overlay && !filtered_path.is_empty() {
                    evicted_bytes += data.len();
                    false
                } else {
                    true
                }
            });
        self.object_bytes
            .set(self.object_bytes.get().saturating_sub(evicted_bytes));
    }

    fn after_live_filters(&self, repo: &Repo) {
        repo.invalidate_all();
        self.reset_batch_readers();
        self.path_filters.borrow_mut().clear();
        *self.attr_checker.borrow_mut() = None;
        self.base_raw_allowed.set(None);
        // Evict overlay blobs and symlinks (which share keys by OID across paths)
        // so a smudge-published `refs/replace/` is observed by subsequent reads,
        // while keeping path-keyed base non-symlink entries cached.
        let mut evicted_bytes = 0_usize;
        self.objects
            .borrow_mut()
            .retain(|(_, filtered_path, _, _), data| {
                if filtered_path.is_empty() {
                    evicted_bytes += data.len();
                    false
                } else {
                    true
                }
            });
        self.object_bytes
            .set(self.object_bytes.get().saturating_sub(evicted_bytes));
    }
}

impl Repo {
    pub(crate) fn for_inspection(&self) -> Self {
        let mut repo = self.clone();
        repo.inspection.get_or_insert_with(Rc::default);
        repo
    }

    pub(crate) fn read_index(&self, overlay: bool, path: Option<&str>) -> Result<Rc<Vec<u8>>> {
        if !overlay {
            return self.cached_base_index();
        }
        let mut cmd = self.command(true);
        cmd.args(["ls-files", "--stage", "-z"]);
        if let Some(cache) = &self.inspection {
            if let Some(bytes) = cache.overlay_index.borrow().as_ref() {
                return Ok(Rc::clone(bytes));
            }
            let bytes = Rc::new(git::checked(&mut cmd, None)?);
            *cache.overlay_index.borrow_mut() = Some(Rc::clone(&bytes));
            *cache.overlay_rows.borrow_mut() = CachedOverlayRows::Unparsed;
            return Ok(bytes);
        }
        if let Some(path) = path {
            cmd.args(["--", path]);
        }
        git::checked(&mut cmd, None).map(Rc::new)
    }

    pub(crate) fn index_rows<'a>(&self, bytes: &'a [u8], overlay: bool, path: &str) -> &'a [u8] {
        if !overlay {
            return self.cached_base_index_rows(bytes, path);
        }
        let Some(cache) = &self.inspection else {
            return bytes;
        };
        let matches_cached =
            cache.overlay_index.borrow().as_ref().is_some_and(|cached| {
                cached.as_ptr() == bytes.as_ptr() && cached.len() == bytes.len()
            });
        if !matches_cached {
            return bytes;
        }
        let mut rows_slot = cache.overlay_rows.borrow_mut();
        if matches!(*rows_slot, CachedOverlayRows::Unparsed) {
            let mut rows = BTreeMap::new();
            let mut valid = true;
            for record in git::records(bytes) {
                let Ok((_, name)) = git::fields(record, "invalid index record") else {
                    valid = false;
                    break;
                };
                let start = record.as_ptr() as usize - bytes.as_ptr() as usize;
                rows.entry(name.to_vec()).or_insert(start);
            }
            *rows_slot = if valid {
                CachedOverlayRows::Indexed(rows)
            } else {
                CachedOverlayRows::Malformed
            };
        }
        // Preserve the original scan's error ordering on malformed listings.
        match &*rows_slot {
            CachedOverlayRows::Indexed(rows) => rows
                .get(path.as_bytes())
                .map_or(&[][..], |&start| &bytes[start..]),
            CachedOverlayRows::Unparsed | CachedOverlayRows::Malformed => bytes,
        }
    }

    pub(crate) fn cached_worktree_roots(
        &self,
        load: impl FnOnce() -> Result<Vec<PathBuf>>,
    ) -> Result<Vec<PathBuf>> {
        match &self.inspection {
            Some(cache) => cache.worktree_roots.get_or_try_init(load).cloned(),
            None => load(),
        }
    }

    pub(crate) fn head_exists(&self, overlay: bool) -> Result<bool> {
        let failure = if overlay {
            "cannot resolve overlay HEAD"
        } else {
            "cannot resolve base HEAD"
        };
        let read = || Ok(self.head_bytes(overlay, failure)?.is_some());
        match &self.inspection {
            Some(cache) => cache.head_exists[usize::from(overlay)]
                .get_or_try_init(read)
                .copied(),
            None => read(),
        }
    }

    pub(crate) fn base_head_exists(&self) -> Result<bool> {
        self.head_exists(false)
    }

    pub(crate) fn head_tree_entry(&self, path: &str, overlay: bool) -> Result<Vec<u8>> {
        let Some(cache) = &self.inspection else {
            return git::checked(
                self.command(overlay)
                    .args(["ls-tree", "-z", "HEAD", "--", path]),
                None,
            );
        };
        let invalid = if overlay {
            "invalid Git tree record"
        } else {
            "invalid tree record"
        };
        let tree = cache.trees[usize::from(overlay)].get_or_try_init(|| -> Result<_> {
            let bytes = git::checked(
                self.command(overlay)
                    .args(["ls-tree", "-r", "-t", "-z", "HEAD"]),
                None,
            )?;
            git::records(&bytes)
                .map(|row| Ok((git::fields(row, invalid)?.1.to_vec(), row.to_vec())))
                .collect()
        })?;
        Ok(tree.get(path.as_bytes()).cloned().unwrap_or_default())
    }

    pub(crate) fn base_tree_entry(&self, path: &str) -> Result<Vec<u8>> {
        self.head_tree_entry(path, false)
    }

    fn read_object_live(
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

    pub(crate) fn read_object(
        &self,
        path: &str,
        overlay: bool,
        mode: &str,
        oid: &str,
    ) -> Result<Vec<u8>> {
        let filtered_path = if overlay || mode == "120000" {
            String::new()
        } else {
            path.to_owned()
        };
        let key = (overlay, filtered_path, mode.to_owned(), oid.to_owned());
        if let Some(cache) = &self.inspection
            && let Some(data) = cache.objects.borrow().get(&key)
        {
            return Ok(data.clone());
        }
        let data = if let Some(cache) = &self.inspection {
            let needs_filters =
                !overlay && mode != "120000" && cache.base_needs_filters(self, path);
            if needs_filters {
                let result = git::checked(
                    self.command(false).args([
                        "cat-file",
                        "--filters",
                        &format!("--path={path}"),
                        oid,
                    ]),
                    None,
                );
                // A smudge filter can publish refs/replace entries or alter
                // attributes/config; reset batch readers, attribute caches, and
                // OID-keyed entries so subsequent reads observe any updates.
                cache.after_live_filters(self);
                result?
            } else if let Ok(data) = cache.read_batch_blob(self, overlay, oid) {
                data
            } else {
                cache.reset_batch_reader(overlay);
                let result = self.read_object_live(path, overlay, mode, oid);
                if !overlay && mode != "120000" {
                    cache.after_live_filters(self);
                }
                result?
            }
        } else {
            self.read_object_live(path, overlay, mode, oid)?
        };
        if let Some(cache) = &self.inspection {
            // Diagnostics must not retain every large owned payload just to avoid
            // repeated subprocesses. Larger reads still use the same Git path.
            const OBJECT_CACHE_LIMIT: usize = 8 * 1024 * 1024;
            let used = cache.object_bytes.get();
            if data.len() <= OBJECT_CACHE_LIMIT.saturating_sub(used) {
                cache.object_bytes.set(used + data.len());
                cache.objects.borrow_mut().insert(key, data.clone());
            }
        }
        Ok(data)
    }
}

/// Pipelined one-shot `cat-file --batch` iterator for `Repo::overlay_snapshots`.
/// Streams one blob at a time with no size cap and falls back transparently to
/// live per-blob reads on any batch error (missing object, partial clone, etc.).
pub(crate) struct BlobStream<'a> {
    repo: &'a Repo,
    entries: btree_map::IntoIter<String, (String, String)>,
    validate: bool,
    pending_queries: Option<Vec<u8>>,
    child: Option<Child>,
    output: Option<BufReader<ChildStdout>>,
    writer: Option<JoinHandle<std::io::Result<()>>>,
    finished: bool,
}

impl<'a> BlobStream<'a> {
    pub fn new(
        repo: &'a Repo,
        entries: BTreeMap<String, (String, String)>,
        validate: bool,
    ) -> Self {
        let mut queries = Vec::new();
        let mut query_count = 0_usize;
        let mut valid_queries = true;
        for (mode, oid) in entries.values() {
            if mode == "160000" {
                continue;
            }
            if oid.contains(['\n', '\r', '\0']) {
                valid_queries = false;
                break;
            }
            queries.extend_from_slice(oid.as_bytes());
            queries.push(b'\n');
            query_count += 1;
        }
        Self {
            repo,
            entries: entries.into_iter(),
            validate,
            pending_queries: (valid_queries && query_count > 1).then_some(queries),
            child: None,
            output: None,
            writer: None,
            finished: false,
        }
    }

    fn ensure_started(&mut self) {
        let Some(queries) = self.pending_queries.take() else {
            return;
        };
        let spawn = self
            .repo
            .overlay_cmd()
            .args(["--no-lazy-fetch", "cat-file", "--buffer", BATCH_FORMAT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = spawn {
            if let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take())
                && let Ok(writer) = thread::Builder::new().spawn(move || stdin.write_all(&queries))
            {
                self.child = Some(child);
                self.output = Some(BufReader::new(stdout));
                self.writer = Some(writer);
            } else {
                drop(child.kill());
                drop(child.wait());
            }
        }
    }

    fn abort_batch(&mut self) {
        self.pending_queries = None;
        self.output = None;
        if let Some(mut child) = self.child.take() {
            drop(child.kill());
            drop(child.wait());
        }
        if let Some(writer) = self.writer.take() {
            drop(writer.join());
        }
    }
}

impl Iterator for BlobStream<'_> {
    type Item = Result<(String, Snapshot)>;

    fn next(&mut self) -> Option<Self::Item> {
        let Some((path, (mode, oid))) = self.entries.next() else {
            self.finished = true;
            return None;
        };
        if mode == "160000" {
            return Some(Err(anyhow::anyhow!(
                "submodules are unsupported at {path:?}"
            )));
        }
        self.ensure_started();
        let value = if let Some(output) = self.output.as_mut() {
            if let Ok(data) = read_batch_blob_frame(output) {
                if self.entries.len() == 0 {
                    self.finished = true;
                }
                Snapshot { mode, data }
            } else {
                self.abort_batch();
                match self.repo.blob(&path, true, mode, &oid) {
                    Ok(value) => value,
                    Err(error) => return Some(Err(error)),
                }
            }
        } else {
            match self.repo.blob(&path, true, mode, &oid) {
                Ok(value) => value,
                Err(error) => return Some(Err(error)),
            }
        };
        if self.validate
            && let Err(error) = value.validate()
        {
            return Some(Err(error));
        }
        Some(Ok((path, value)))
    }
}

impl Drop for BlobStream<'_> {
    fn drop(&mut self) {
        if self.finished {
            if let Some(writer) = self.writer.take() {
                drop(writer.join());
            }
            self.output = None;
            if let Some(mut child) = self.child.take() {
                drop(child.wait());
            }
        } else {
            self.abort_batch();
        }
    }
}

/// A fresh Git process for one speculative pass over the overlay index. Git
/// resolves stage zero, applies replace refs and reads loose or packed blobs.
/// Any unsupported protocol, missing object or unexpected mode takes the caller
/// back to the ordinary live path, which owns hydration and diagnostics.
pub(crate) struct OverlayReader {
    digest: Sha256,
    child: Option<Child>,
    input: Option<JoinHandle<std::io::Result<()>>>,
    output: Option<BufReader<ChildStdout>>,
}

impl OverlayReader {
    pub fn new(
        repo: &Repo,
        manifest: &Manifest,
        index: &BTreeMap<String, (String, String)>,
    ) -> Result<Self> {
        const FORMAT: &str = "--batch=%(rest) %(objecttype) %(objectsize)";
        let mut queries = Vec::new();
        // Non-whiteout entries have the same sorted order in the manifest and
        // expanded layout. Additional masked leaves have no overlay blob.
        for (path, entry) in &manifest.entries {
            if entry.kind != Kind::Delete {
                let (mode, oid) = index.get(path).context("index entry missing")?;
                writeln!(queries, "{oid} {mode}")?;
            }
        }
        if queries.is_empty() {
            return Ok(Self {
                digest: Sha256::default(),
                child: None,
                input: None,
                output: None,
            });
        }
        let mut child = repo
            .overlay_cmd()
            .args(["--no-lazy-fetch", "cat-file", "--buffer", FORMAT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let output = BufReader::new(child.stdout.take().context("missing Git stdout")?);
        let stdin = child.stdin.take().context("missing Git stdin")?;
        let mut reader = Self {
            digest: Sha256::default(),
            child: Some(child),
            output: Some(output),
            input: None,
        };
        let mut stdin = stdin;
        reader.input = Some(thread::Builder::new().spawn(move || stdin.write_all(&queries))?);
        Ok(reader)
    }

    fn read_header(
        output: &mut BufReader<ChildStdout>,
        digest: &mut Sha256,
    ) -> Result<(String, usize)> {
        let mut header = String::new();
        output.read_line(&mut header)?;
        digest.update(header.as_bytes());
        let header = header.strip_suffix('\n').context("incomplete Git header")?;
        let (mode, size) = header
            .split_once(" blob ")
            .context("invalid Git blob header")?;
        ensure!(
            matches!(mode, "100644" | "100755" | "120000"),
            "invalid blob mode"
        );
        Ok((mode.to_owned(), size.parse::<usize>()?))
    }

    pub fn next_blob(&mut self) -> Result<Snapshot> {
        let output = self.output.as_mut().context("unexpected Git blob read")?;
        let (mode, size) = Self::read_header(output, &mut self.digest)?;
        ensure!(size <= 1024 * 1024, "large blob uses the live reader");
        let mut data = vec![0; size];
        output.read_exact(&mut data)?;
        let mut terminator = [1];
        output.read_exact(&mut terminator)?;
        ensure!(terminator == [b'\n'], "incomplete Git blob");
        self.digest.update(&data);
        self.digest.update(terminator);
        Ok(Snapshot { mode, data })
    }

    pub fn skip_blob(&mut self) -> Result<()> {
        let output = self.output.as_mut().context("unexpected Git blob read")?;
        let (_, size) = Self::read_header(output, &mut self.digest)?;
        let mut remaining = size;
        let mut buffer = [0_u8; 8192];
        while remaining > 0 {
            let chunk = remaining.min(buffer.len());
            output.read_exact(&mut buffer[..chunk])?;
            self.digest.update(&buffer[..chunk]);
            remaining -= chunk;
        }
        let mut terminator = [1];
        output.read_exact(&mut terminator)?;
        ensure!(terminator == [b'\n'], "incomplete Git blob");
        self.digest.update(terminator);
        Ok(())
    }

    pub fn fingerprint(mut self) -> Result<[u8; 32]> {
        if let Some(output) = self.output.as_mut() {
            std::io::copy(output, &mut self.digest)?;
        }
        self.finish()
    }

    pub fn finish(mut self) -> Result<[u8; 32]> {
        if let Some(output) = self.output.as_mut() {
            ensure!(output.fill_buf()?.is_empty(), "unexpected Git records");
        }
        if let Some(writer) = self.input.take() {
            writer.join().ok().context("Git writer failed")??;
        }
        if let Some(mut child) = self.child.take() {
            ensure!(child.wait()?.success(), "Git index reader failed");
        }
        Ok(self.digest.finalize_reset().into())
    }
}

impl Drop for OverlayReader {
    fn drop(&mut self) {
        self.output = None;
        if let Some(mut child) = self.child.take() {
            drop(child.kill());
            drop(child.wait());
        }
        if let Some(writer) = self.input.take() {
            drop(writer.join());
        }
    }
}
