//! Git reads for diagnostics and bounded, speculative apply checks.
//!
//! Only diagnostics opt into the command-local cache. Failed reads are not cached, and filtered
//! base blobs remain keyed by their exact path as well as object and mode.
use crate::{
    git,
    model::{Kind, Manifest, Snapshot},
    repo::Repo,
};
use anyhow::{Context as _, Result, ensure};
use once_cell::unsync::OnceCell;
use sha2::{Digest as _, Sha256};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    process::{Child, ChildStdout, Stdio},
    rc::Rc,
    thread::{self, JoinHandle},
};

type IndexRows = BTreeMap<Vec<u8>, usize>;
type TreeRecords = BTreeMap<Vec<u8>, Vec<u8>>;
type ObjectKey = (bool, String, String, String);

#[derive(Clone, Debug, Default)]
pub(crate) struct ReadCache {
    indexes: [OnceCell<Rc<Vec<u8>>>; 2],
    rows: [OnceCell<Option<IndexRows>>; 2],
    head_exists: OnceCell<bool>,
    tree: OnceCell<TreeRecords>,
    objects: RefCell<BTreeMap<ObjectKey, Vec<u8>>>,
    object_bytes: Cell<usize>,
}

impl Repo {
    pub(crate) fn for_inspection(&self) -> Self {
        let mut repo = self.clone();
        repo.inspection.get_or_insert_with(Rc::default);
        repo
    }

    pub(crate) fn read_index(&self, overlay: bool, path: Option<&str>) -> Result<Rc<Vec<u8>>> {
        let mut cmd = self.command(overlay);
        cmd.args(["ls-files", "--stage", "-z"]);
        if let Some(cache) = &self.inspection {
            return cache.indexes[usize::from(overlay)]
                .get_or_try_init(|| git::checked(&mut cmd, None).map(Rc::new))
                .cloned();
        }
        if let Some(path) = path {
            cmd.args(["--", path]);
        }
        git::checked(&mut cmd, None).map(Rc::new)
    }

    pub(crate) fn index_rows<'a>(&self, bytes: &'a [u8], overlay: bool, path: &str) -> &'a [u8] {
        let Some(cache) = &self.inspection else {
            return bytes;
        };
        let rows = cache.rows[usize::from(overlay)].get_or_init(|| {
            let mut rows = BTreeMap::new();
            for record in git::records(bytes) {
                let (_, name) = git::fields(record, "invalid index record").ok()?;
                let start = record.as_ptr() as usize - bytes.as_ptr() as usize;
                rows.entry(name.to_vec()).or_insert(start);
            }
            Some(rows)
        });
        // Preserve the original scan's error ordering on malformed listings.
        rows.as_ref().map_or(bytes, |rows| {
            rows.get(path.as_bytes())
                .map_or(&[][..], |&start| &bytes[start..])
        })
    }

    pub(crate) fn base_head_exists(&self) -> Result<bool> {
        let read = || {
            Ok(self
                .head_bytes(false, "cannot resolve base HEAD")?
                .is_some())
        };
        match &self.inspection {
            Some(cache) => cache.head_exists.get_or_try_init(read).copied(),
            None => read(),
        }
    }

    pub(crate) fn base_tree_entry(&self, path: &str) -> Result<Vec<u8>> {
        let Some(cache) = &self.inspection else {
            return self.base(["ls-tree", "-z", "HEAD", "--", path]);
        };
        let tree = cache.tree.get_or_try_init(|| -> Result<_> {
            let bytes = self.base(["ls-tree", "-r", "-t", "-z", "HEAD"])?;
            git::records(&bytes)
                .map(|row| {
                    Ok((
                        git::fields(row, "invalid tree record")?.1.to_vec(),
                        row.to_vec(),
                    ))
                })
                .collect()
        })?;
        Ok(tree.get(path.as_bytes()).cloned().unwrap_or_default())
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
        let mut command = self.command(overlay);
        command.arg("cat-file");
        if overlay || mode == "120000" {
            command.arg("blob");
        } else {
            command.args(["--filters", &format!("--path={path}")]);
        }
        let data = git::checked(command.arg(oid), None)?;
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

/// A fresh Git process for one speculative pass over the overlay index. Git
/// resolves stage zero, applies replace refs and reads loose or packed blobs.
/// Any unsupported protocol, missing object or unexpected mode takes the caller
/// back to the ordinary live path, which owns hydration and diagnostics.
pub(crate) struct OverlayReader {
    digest: Sha256,
    child: Child,
    input: Option<JoinHandle<std::io::Result<()>>>,
    output: BufReader<ChildStdout>,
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
        let mut child = repo
            .overlay_cmd()
            .args(["--no-lazy-fetch", "cat-file", "--buffer", FORMAT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let output = BufReader::new(child.stdout.take().context("missing Git stdout")?);
        let mut reader = Self {
            digest: Sha256::default(),
            child,
            output,
            input: None,
        };
        let mut stdin = reader.child.stdin.take().context("missing Git stdin")?;
        reader.input = Some(thread::Builder::new().spawn(move || stdin.write_all(&queries))?);
        Ok(reader)
    }

    pub fn next_blob(&mut self) -> Result<Snapshot> {
        let mut header = String::new();
        self.output.read_line(&mut header)?;
        self.digest.update(header.as_bytes());
        let header = header.strip_suffix('\n').context("incomplete Git header")?;
        let (mode, size) = header
            .split_once(" blob ")
            .context("invalid Git blob header")?;
        ensure!(
            matches!(mode, "100644" | "100755" | "120000"),
            "invalid blob mode"
        );
        let size = size.parse::<usize>()?;
        ensure!(size <= 1024 * 1024, "large blob uses the live reader");
        let mut data = vec![0; size];
        self.output.read_exact(&mut data)?;
        let mut terminator = [1];
        self.output.read_exact(&mut terminator)?;
        ensure!(terminator == [b'\n'], "incomplete Git blob");
        self.digest.update(&data);
        self.digest.update(terminator);
        Ok(Snapshot {
            mode: mode.into(),
            data,
        })
    }

    pub fn fingerprint(mut self) -> Result<[u8; 32]> {
        std::io::copy(&mut self.output, &mut self.digest)?;
        self.finish()
    }

    pub fn finish(mut self) -> Result<[u8; 32]> {
        ensure!(self.output.fill_buf()?.is_empty(), "unexpected Git records");
        self.input
            .take()
            .context("missing Git writer")?
            .join()
            .ok()
            .context("Git writer failed")??;
        ensure!(self.child.wait()?.success(), "Git index reader failed");
        Ok(self.digest.finalize_reset().into())
    }
}

impl Drop for OverlayReader {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
        if let Some(writer) = self.input.take() {
            drop(writer.join());
        }
    }
}
