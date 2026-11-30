//! Bounded native backing watches for caller-invariant kernel metadata and data.
//!
//! Watches are acquired lazily through native backing handles, never by walking
//! the mounted project. Kernel invalidations can wait for FUSE requests, so they
//! run on an owned worker; native events are collected independently of it.
use crate::{Error, Result, nodes::Nodes, view::View};
use cap_std::fs::{Dir, MetadataExt};
use fuser::{INodeNo, Notifier};
use notify::{EventKind, RecursiveMode, Watcher, event::ModifyKind};
use parking_lot::{Condvar, Mutex, RwLock};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(crate) const TTL: Duration = Duration::from_secs(1);
const WATCH_LIMIT: usize = 256;
const ENTRY_LIMIT: usize = 1024;
const QUEUE_LIMIT: usize = 64;
const EVENT_LIMIT: usize = 4096;

/// What happened to one watched name since it was last processed.
#[derive(Clone, Copy, Default)]
struct Changes {
    created: bool,
    removed: bool,
    written: bool,
    attributes: bool,
}
impl Changes {
    fn add(&mut self, kind: EventKind) {
        match kind {
            EventKind::Access(_) => {}
            EventKind::Create(_) => self.created = true,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => self.removed = true,
            EventKind::Modify(ModifyKind::Metadata(_)) => self.attributes = true,
            EventKind::Any | EventKind::Modify(_) | EventKind::Other => self.written = true,
        }
    }
}

type Key = (u64, u64);

struct Directory {
    backing: Dir,
    native: PathBuf,
    used: Instant,
    /// Every FUSE inode of one backing directory shares its native watch.
    parents: HashSet<u64>,
    dead: bool,
    /// Published names, including misses, with the time their entry expires.
    entries: HashMap<OsString, Instant>,
    /// Names whose data pages the kernel may hold; pages outlive entries.
    data: HashSet<OsString>,
}
impl Directory {
    fn remember(&mut self, name: Option<&OsStr>) -> bool {
        let Some(name) = name else {
            return true;
        };
        let now = Instant::now();
        if !self.entries.contains_key(name) && self.entries.len() >= ENTRY_LIMIT {
            self.entries.retain(|_, expires| *expires > now);
            if self.entries.len() >= ENTRY_LIMIT {
                return false;
            }
        }
        self.entries.insert(name.into(), now + TTL);
        true
    }
    /// Everything published from this directory under one of its inodes.
    fn published(&self, parent: u64) -> Vec<Invalidation> {
        std::iter::once(Invalidation::Attributes(parent))
            .chain(
                self.entries
                    .keys()
                    .chain(
                        self.data
                            .iter()
                            .filter(|name| !self.entries.contains_key(*name)),
                    )
                    .map(|name| Invalidation::Entry(parent, name.clone())),
            )
            .collect()
    }
}

#[derive(Default)]
struct State {
    directories: HashMap<Key, Directory>,
    parents: HashMap<u64, Key>,
    paths: HashMap<PathBuf, Key>,
    watcher: Option<notify::RecommendedWatcher>,
}

enum Invalidation {
    Attributes(u64),
    Entry(u64, OsString),
}

/// Work for the notification worker. Adding to it never waits: repeated events
/// combine by name, and exhausting a bound requests recovery or a full flush.
#[derive(Default)]
struct Inbox {
    generation: u64,
    events: HashMap<PathBuf, Changes>,
    lost: bool,
    error: Option<Error>,
    changed: Vec<Vec<PathBuf>>,
    attributes: Vec<u64>,
    flush: bool,
    evict: bool,
    stop: bool,
}
impl Inbox {
    fn idle(&self) -> bool {
        self.events.is_empty()
            && !self.lost
            && self.error.is_none()
            && self.changed.is_empty()
            && self.attributes.is_empty()
            && !self.flush
            && !self.evict
            && !self.stop
    }
}

struct Shared {
    state: Mutex<State>,
    inbox: Arc<Incoming>,
    nodes: Arc<Nodes>,
    notifier: RwLock<Option<Notifier>>,
    view: Weak<View>,
    failed: AtomicBool,
    warning: Mutex<Option<Error>>,
}

#[derive(Default)]
struct Incoming {
    inbox: Mutex<Inbox>,
    wake: Condvar,
    /// Set from event loss until recovery: nothing may be cached meanwhile.
    paused: AtomicBool,
}
impl Incoming {
    fn change(&self, change: impl FnOnce(&mut Inbox)) {
        change(&mut self.inbox.lock());
        self.wake.notify_one();
    }
    fn event(&self, generation: u64, event: notify::Result<notify::Event>) {
        self.change(|inbox| {
            if inbox.generation != generation {
                return;
            }
            match event {
                Err(error) => inbox.error = Some(error.into()),
                Ok(event) if event.need_rescan() => inbox.lost = true,
                Ok(event) if matches!(event.kind, EventKind::Access(_)) => {}
                Ok(event) => {
                    for path in event.paths {
                        if inbox.lost || inbox.error.is_some() {
                            break;
                        }
                        if !inbox.events.contains_key(&path) && inbox.events.len() >= EVENT_LIMIT {
                            inbox.lost = true;
                            break;
                        }
                        inbox.events.entry(path).or_default().add(event.kind);
                    }
                }
            }
            if inbox.lost || inbox.error.is_some() {
                self.paused.store(true, Ordering::Release);
                inbox.events.clear();
            }
        });
    }
}

pub(crate) struct Cache {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}
impl Cache {
    pub(crate) fn new(view: Weak<View>, nodes: Arc<Nodes>) -> Result<Self> {
        let inbox = Arc::new(Incoming::default());
        let watcher = watcher(&inbox, 0)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                watcher: Some(watcher),
                ..State::default()
            }),
            inbox,
            nodes,
            notifier: RwLock::new(None),
            view,
            failed: AtomicBool::new(false),
            warning: Mutex::new(None),
        });
        let work = shared.clone();
        let worker = thread::Builder::new()
            .name("overlay-metadata".into())
            .spawn(move || work.run())?;
        Ok(Self {
            shared,
            worker: Mutex::new(Some(worker)),
        })
    }
    pub(crate) fn bind(&self, notifier: Notifier) {
        *self.shared.notifier.write() = Some(notifier);
    }
    /// Cover a name in the directory at `path`, or with no name the directory's
    /// own attributes, before its metadata is read and published.
    pub(crate) fn watch(
        &self,
        view: &View,
        parent: u64,
        path: &Path,
        name: Option<&OsStr>,
    ) -> bool {
        self.with_directory(view, parent, path, |directory| directory.remember(name))
    }
    /// Cover a file's data pages as well, which can outlive its entry.
    pub(crate) fn watch_data(&self, view: &View, parent: u64, path: &Path, name: &OsStr) -> bool {
        self.with_directory(view, parent, path, |directory| {
            if !directory.remember(Some(name))
                || (!directory.data.contains(name) && directory.data.len() >= ENTRY_LIMIT)
            {
                return false;
            }
            directory.data.insert(name.into());
            true
        })
    }
    fn with_directory(
        &self,
        view: &View,
        parent: u64,
        path: &Path,
        cover: impl FnOnce(&mut Directory) -> bool,
    ) -> bool {
        let shared = &self.shared;
        if shared.failed.load(Ordering::Acquire) || shared.inbox.paused.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = shared.state.lock();
        let state = &mut *guard;
        let key = match state.parents.get(&parent) {
            Some(key) => *key,
            None => {
                // Directories only overlays supply have no cacheable entries.
                let Ok(backing) = view.layers[0].root.open_dir(path) else {
                    return false;
                };
                let Ok(info) = backing.dir_metadata() else {
                    return false;
                };
                let key = (info.dev(), info.ino());
                if !state.directories.contains_key(&key) {
                    if state.directories.len() >= WATCH_LIMIT {
                        drop(guard);
                        shared.inbox.change(|inbox| inbox.evict = true);
                        return false;
                    }
                    let native = PathBuf::from(format!("/proc/self/fd/{}", backing.as_raw_fd()));
                    let Some(watcher) = state.watcher.as_mut() else {
                        return false;
                    };
                    if watcher.watch(&native, RecursiveMode::NonRecursive).is_err() {
                        return false;
                    }
                    state.paths.insert(native.clone(), key);
                    state.directories.insert(
                        key,
                        Directory {
                            backing,
                            native,
                            used: Instant::now(),
                            parents: HashSet::new(),
                            dead: false,
                            entries: HashMap::new(),
                            data: HashSet::new(),
                        },
                    );
                }
                state.parents.insert(parent, key);
                key
            }
        };
        let Some(directory) = state.directories.get_mut(&key) else {
            return false;
        };
        directory.parents.insert(parent);
        directory.used = Instant::now();
        !directory.dead && cover(directory)
    }
    /// Invalidate everything published, after a change that names no paths.
    pub(crate) fn flush(&self) {
        self.shared.inbox.change(|inbox| inbox.flush = true);
    }
    /// Invalidate the given paths and everything beneath them.
    pub(crate) fn changed(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.shared.inbox.change(|inbox| {
            if inbox.changed.len() >= QUEUE_LIMIT {
                inbox.flush = true;
            } else {
                inbox.changed.push(paths);
            }
        });
    }
    /// Invalidate one inode's attributes, which leaves its entries intact.
    pub(crate) fn attribute(&self, ino: u64) {
        self.shared.inbox.change(|inbox| {
            if inbox.attributes.len() >= QUEUE_LIMIT {
                inbox.flush = true;
            } else {
                inbox.attributes.push(ino);
            }
        });
    }
    pub(crate) fn warning(&self) -> Option<Error> {
        self.shared.warning.lock().take()
    }
}
impl Drop for Cache {
    fn drop(&mut self) {
        // Stop watch acquisition before joining: requests can still finish
        // while a busy mount is being released.
        self.shared.failed.store(true, Ordering::Release);
        self.shared.inbox.change(|inbox| inbox.stop = true);
        if let Some(worker) = self.worker.get_mut().take() {
            let _ = worker.join();
        }
        self.shared.state.lock().watcher.take();
    }
}

fn watcher(inbox: &Arc<Incoming>, generation: u64) -> Result<notify::RecommendedWatcher> {
    let inbox = inbox.clone();
    Ok(crate::notifications::changes(move |event| {
        inbox.event(generation, event);
    })?)
}

impl Shared {
    fn disable(&self, error: Error) {
        if !self.failed.swap(true, Ordering::AcqRel) {
            *self.warning.lock() = Some(error.context("disable metadata caching"));
            self.inbox.change(|inbox| inbox.flush = true);
        }
    }
    fn notification(&self, result: io::Result<()>) {
        if let Err(error) = result
            && !matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENODEV))
        {
            self.disable(error.into());
        }
    }
    /// Drop an inode's cached attributes, and from a nonnegative offset its data.
    fn inode(&self, ino: u64, offset: i64) {
        if let Some(notifier) = self.notifier.read().as_ref() {
            self.notification(notifier.inval_inode(INodeNo(ino), offset, 0));
        }
    }
    fn entry(&self, parent: u64, name: &OsStr) {
        if let Some(child) = self.child(parent, name) {
            self.inode(child, 0);
        }
        if let Some(notifier) = self.notifier.read().as_ref() {
            self.notification(notifier.inval_entry(INodeNo(parent), name));
        }
    }
    fn child(&self, parent: u64, name: &OsStr) -> Option<u64> {
        self.nodes.at(&self.named(parent, name)?)
    }
    fn named(&self, parent: u64, name: &OsStr) -> Option<PathBuf> {
        let parent = self.nodes.path(parent)?;
        Some(if parent == Path::new(".") {
            PathBuf::from(name)
        } else {
            parent.join(name)
        })
    }
    fn invalidate(&self, invalidations: Vec<Invalidation>) {
        for invalidation in invalidations {
            match invalidation {
                Invalidation::Attributes(ino) => self.inode(ino, -1),
                Invalidation::Entry(parent, name) => self.entry(parent, &name),
            }
        }
    }
    fn invalidate_all(&self) {
        let published = self
            .state
            .lock()
            .directories
            .values()
            .flat_map(|directory| {
                directory
                    .parents
                    .iter()
                    .flat_map(|parent| directory.published(*parent))
            })
            .collect();
        self.invalidate(published);
    }
    fn invalidate_paths(&self, names: &[PathBuf]) {
        let parents: Vec<_> = self.state.lock().parents.keys().copied().collect();
        let parents: Vec<_> = parents
            .into_iter()
            .filter_map(|ino| Some((ino, self.nodes.path(ino)?)))
            .collect();
        let mut invalidations = Vec::new();
        let state = self.state.lock();
        for (ino, parent) in parents {
            let Some(directory) = state
                .parents
                .get(&ino)
                .and_then(|key| state.directories.get(key))
            else {
                continue;
            };
            for name in names {
                let above = name
                    .parent()
                    .filter(|above| !above.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                if parent == above
                    && let Some(last) = name.file_name()
                {
                    invalidations.push(Invalidation::Attributes(ino));
                    invalidations.push(Invalidation::Entry(ino, last.into()));
                }
                if name == Path::new(".") || parent.starts_with(name) {
                    invalidations.extend(directory.published(ino));
                }
            }
        }
        drop(state);
        self.invalidate(invalidations);
    }
    fn event(&self, path: &Path, changes: Changes) {
        let name = path.file_name().unwrap_or_default();
        let (itself, parents) = {
            let mut state = self.state.lock();
            let own = state.paths.get(path).copied();
            let key = own.or_else(|| {
                path.parent()
                    .and_then(|parent| state.paths.get(parent))
                    .copied()
            });
            let Some(directory) = key.and_then(|key| state.directories.get_mut(&key)) else {
                return;
            };
            if own.is_some() && changes.removed {
                // A moved or deleted directory's watch no longer proves that
                // pathname is covered, even for a later inode found there.
                directory.dead = true;
            }
            (
                own.is_some(),
                directory.parents.iter().copied().collect::<Vec<_>>(),
            )
        };
        for parent in &parents {
            if itself {
                self.inode(*parent, -1);
            } else if changes.created || changes.removed {
                self.inode(*parent, -1);
                self.entry(*parent, name);
            } else if let Some(path) = self.named(*parent, name)
                && let Some(child) = self.nodes.at(&path)
                && (self.nodes.data_cached(child)
                    || self
                        .view
                        .upgrade()
                        .is_some_and(|view| view.project_namespace(&path)))
            {
                // Writes and permission changes preserve the directory entry,
                // and permission changes preserve data.
                self.inode(child, if changes.written { 0 } else { -1 });
            }
        }
        if changes.removed {
            if let Some(view) = self.view.upgrade() {
                view.sniffs.clear();
            }
            // Only descendants of a moved directory lose path coverage.
            let names: Vec<_> = parents
                .iter()
                .filter_map(|parent| {
                    if itself {
                        self.nodes.path(*parent)
                    } else {
                        self.named(*parent, name)
                    }
                })
                .collect();
            self.invalidate_paths(&names);
        }
    }
    /// Event loss can hide watch deletion and directory moves, not just writes.
    /// Replace the watcher, rearm native handles and verify path identities
    /// before allowing reuse. Watch before invalidating: even held descriptors
    /// need subsequent writes delivered without another lookup.
    fn recover(&self) {
        let Some(view) = self.view.upgrade() else {
            return;
        };
        let generation = {
            let mut inbox = self.inbox.inbox.lock();
            inbox.generation += 1;
            inbox.events.clear();
            inbox.lost = false;
            inbox.generation
        };
        let rearmed = watcher(&self.inbox, generation).and_then(|mut watcher| {
            let mut state = self.state.lock();
            for (key, directory) in &mut state.directories {
                watcher.watch(&directory.native, RecursiveMode::NonRecursive)?;
                // An inode the kernel forgot is covered anew when it is found.
                directory.parents.retain(|parent| {
                    let known = self.nodes.path(*parent);
                    directory.dead |= known.as_ref().is_some_and(|path| {
                        view.layers[0]
                            .root
                            .metadata(path)
                            .map_or(true, |info| (info.dev(), info.ino()) != *key)
                    });
                    known.is_some()
                });
            }
            let State {
                directories,
                parents,
                ..
            } = &mut *state;
            parents.retain(|parent, key| directories[key].parents.contains(parent));
            state.watcher = Some(watcher);
            Ok(())
        });
        if let Err(error) = rearmed {
            self.disable(error);
        }
        view.sniffs.clear();
        self.invalidate_all();
        let inbox = self.inbox.inbox.lock();
        if !inbox.lost && inbox.error.is_none() {
            self.inbox.paused.store(false, Ordering::Release);
        }
    }
    /// Recycle watch capacity instead of excluding every directory first
    /// accessed after the cap. The watch is removed before its slot is free, or
    /// a concurrent watch of the same directory would be removed with it.
    fn evict(&self) {
        let mut invalidations = Vec::new();
        let evicted = {
            let mut guard = self.state.lock();
            let state = &mut *guard;
            if state.directories.len() < WATCH_LIMIT {
                return;
            }
            let Some(key) = state
                .directories
                .iter()
                .min_by_key(|(_, directory)| directory.used)
                .map(|(key, _)| *key)
            else {
                return;
            };
            let Some(directory) = state.directories.remove(&key) else {
                return;
            };
            let unwatched = state
                .watcher
                .as_mut()
                .map_or(Ok(()), |watcher| watcher.unwatch(&directory.native));
            for parent in &directory.parents {
                state.parents.remove(parent);
                invalidations.extend(directory.published(*parent));
            }
            state.paths.remove(&directory.native);
            if let Err(error) = unwatched
                && !matches!(error.kind, notify::ErrorKind::WatchNotFound)
            {
                drop(guard);
                self.disable(error.into());
            }
            directory
        };
        self.invalidate(invalidations);
        // The native handle outlives the watch on its descriptor path.
        drop(evicted.backing);
    }
    fn run(&self) {
        loop {
            let work = {
                let mut inbox = self.inbox.inbox.lock();
                self.inbox.wake.wait_while(&mut inbox, |inbox| inbox.idle());
                if inbox.stop {
                    return;
                }
                Inbox {
                    generation: inbox.generation,
                    events: std::mem::take(&mut inbox.events),
                    lost: std::mem::take(&mut inbox.lost),
                    error: inbox.error.take(),
                    changed: std::mem::take(&mut inbox.changed),
                    attributes: std::mem::take(&mut inbox.attributes),
                    flush: std::mem::take(&mut inbox.flush),
                    evict: std::mem::take(&mut inbox.evict),
                    stop: false,
                }
            };
            if let Some(error) = work.error {
                self.disable(error);
                self.invalidate_all();
            } else if work.lost {
                self.recover();
            } else {
                for (path, changes) in work.events {
                    self.event(&path, changes);
                }
            }
            if work.flush {
                self.invalidate_all();
            } else {
                for names in &work.changed {
                    self.invalidate_paths(names);
                }
            }
            for ino in work.attributes {
                self.inode(ino, -1);
            }
            if work.evict {
                self.evict();
            }
        }
    }
}
#[cfg(test)]
#[path = "../tests/unit/metadata.rs"]
mod tests;
