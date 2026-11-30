//! Command-local Git reads for status and the non-mutating doctor pass.
//!
//! Mutation repositories never opt in. Failed reads are not cached, and filtered
//! base blobs remain keyed by their exact path as well as object and mode.
use crate::{git, repo::Repo};
use anyhow::Result;
use once_cell::unsync::OnceCell;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

type TreeRecords = BTreeMap<Vec<u8>, Vec<u8>>;
type ObjectKey = (bool, String, String, String);

#[derive(Clone, Debug, Default)]
pub(crate) struct ReadCache {
    indexes: [OnceCell<Rc<Vec<u8>>>; 2],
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
