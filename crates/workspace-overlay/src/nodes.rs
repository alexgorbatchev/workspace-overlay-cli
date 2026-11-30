//! Kernel inode references and the paths they were looked up under.
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, HashMap},
    fs::Metadata,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// The state of an opened project file whose pages the kernel may keep.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Version {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
impl From<&Metadata> for Version {
    fn from(info: &Metadata) -> Self {
        Self {
            device: info.dev(),
            inode: info.ino(),
            size: info.size(),
            modified: (info.mtime(), info.mtime_nsec()),
            changed: (info.ctime(), info.ctime_nsec()),
        }
    }
}

#[derive(Default)]
struct Node {
    /// Hard links share an inode. The path looked up last comes last: a path
    /// renamed outside the mount stays behind until the kernel forgets it.
    paths: Vec<PathBuf>,
    lookups: u64,
    version: Option<Version>,
    data_cached: bool,
}

#[derive(Default)]
struct Index {
    nodes: HashMap<u64, Node>,
    paths: BTreeMap<PathBuf, u64>,
}

pub(crate) struct Nodes(Mutex<Index>);

impl Nodes {
    pub(crate) fn new() -> Self {
        let nodes = Self(Mutex::new(Index::default()));
        nodes.register(Path::new("."), 1);
        nodes
    }
    pub(crate) fn path(&self, ino: u64) -> Option<PathBuf> {
        self.0.lock().nodes.get(&ino)?.paths.last().cloned()
    }
    pub(crate) fn at(&self, path: &Path) -> Option<u64> {
        self.0.lock().paths.get(path).copied()
    }
    pub(crate) fn register(&self, path: &Path, ino: u64) {
        let mut index = self.0.lock();
        match index.paths.insert(path.into(), ino) {
            Some(previous) if previous != ino => {
                if let Some(node) = index.nodes.get_mut(&previous) {
                    node.paths.retain(|known| known != path);
                }
            }
            _ => {}
        }
        let node = index.nodes.entry(ino).or_default();
        node.lookups += 1;
        if node.paths.last().is_none_or(|last| last != path) {
            node.paths.retain(|known| known != path);
            node.paths.push(path.into());
        }
    }
    pub(crate) fn forget(&self, ino: u64, count: u64) {
        let mut index = self.0.lock();
        let Some(node) = index.nodes.get_mut(&ino) else {
            return;
        };
        node.lookups = node.lookups.saturating_sub(count);
        if node.lookups > 0 || ino == 1 {
            return;
        }
        if let Some(node) = index.nodes.remove(&ino) {
            for path in node.paths {
                if index.paths.get(&path) == Some(&ino) {
                    index.paths.remove(&path);
                }
            }
        }
    }
    pub(crate) fn removed(&self, path: &Path) {
        let mut index = self.0.lock();
        if let Some(ino) = index.paths.remove(path)
            && let Some(node) = index.nodes.get_mut(&ino)
        {
            node.paths.retain(|known| known != path);
        }
    }
    /// Move a path and everything beneath it, replacing what the target named.
    pub(crate) fn moved(&self, source: &Path, destination: &Path) {
        let mut index = self.0.lock();
        let beneath = |index: &Index, root: &Path| -> Vec<(PathBuf, u64)> {
            index
                .paths
                .range(root.to_path_buf()..)
                .take_while(|(path, _)| path.starts_with(root))
                .map(|(path, ino)| (path.clone(), *ino))
                .collect()
        };
        for (path, ino) in beneath(&index, destination) {
            index.paths.remove(&path);
            if let Some(node) = index.nodes.get_mut(&ino) {
                node.paths.retain(|known| *known != path);
            }
        }
        for (path, ino) in beneath(&index, source) {
            index.paths.remove(&path);
            let tail = path.strip_prefix(source).expect("ranged prefix");
            let moved = if tail.as_os_str().is_empty() {
                destination.to_path_buf()
            } else {
                destination.join(tail)
            };
            if let Some(node) = index.nodes.get_mut(&ino) {
                for known in &mut node.paths {
                    if *known == path {
                        known.clone_from(&moved);
                    }
                }
            }
            index.paths.insert(moved, ino);
        }
    }
    /// Record the version the kernel has pages of, returning whether it is the
    /// one it already had.
    pub(crate) fn cache_data(&self, ino: u64, version: Version) -> bool {
        let mut index = self.0.lock();
        let Some(node) = index.nodes.get_mut(&ino) else {
            return false;
        };
        node.data_cached = true;
        node.version.replace(version) == Some(version)
    }
    pub(crate) fn drop_version(&self, ino: u64) {
        if let Some(node) = self.0.lock().nodes.get_mut(&ino) {
            node.version = None;
        }
    }
    pub(crate) fn data_cached(&self, ino: u64) -> bool {
        self.0
            .lock()
            .nodes
            .get(&ino)
            .is_some_and(|node| node.data_cached)
    }
}

#[cfg(test)]
#[path = "../tests/unit/nodes.rs"]
mod tests;
