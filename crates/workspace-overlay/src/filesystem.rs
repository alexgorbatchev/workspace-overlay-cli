//! Native FUSE dispatch. Kernel references and open descriptions have separate ownership.
use crate::{
    Cancellation,
    attributes::Change,
    file::{Found, OpenFile, attributes},
    metadata::TTL,
    nodes::Nodes,
    view::{View, errno},
};
use cap_std::fs::{Dir, FileTypeExt};
use fuser::*;
use parking_lot::Mutex;
use std::{
    collections::{HashMap, VecDeque},
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

/// The kernel's mark of a whole-file lock request.
const FUSE_LK_FLOCK: u32 = 1;
/// Names are enumerated without inode numbers, which a lookup supplies. Zero
/// would mark an entry that some readers skip.
const UNKNOWN_INODE: u64 = 0xffff_ffff;
/// Interrupts remembered because their request was not waiting yet.
const EARLY_INTERRUPTS: usize = 64;

/// Lock requests waiting for another holder, by request.
#[derive(Default)]
struct Waiting {
    locks: HashMap<u64, Cancellation>,
    early: VecDeque<u64>,
}
struct Directory {
    entries: Vec<(OsString, FileType)>,
    backing: Dir,
}
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Counts {
    pub(crate) lookups: AtomicU64,
    pub(crate) attrs: AtomicU64,
    pub(crate) reads: AtomicU64,
}
pub(crate) struct Filesystem {
    #[cfg(test)]
    pub(crate) counts: Arc<Counts>,
    pub(crate) cache: Arc<crate::metadata::Cache>,
    view: Arc<View>,
    nodes: Arc<Nodes>,
    files: Mutex<HashMap<u64, Arc<OpenFile>>>,
    directories: Mutex<HashMap<u64, Arc<Directory>>>,
    next: AtomicU64,
    cancelled: Cancellation,
    waiting: Arc<Mutex<Waiting>>,
    lock_workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
}
fn kind(value: cap_std::fs::FileType) -> FileType {
    if value.is_dir() {
        FileType::Directory
    } else if value.is_symlink() {
        FileType::Symlink
    } else if value.is_fifo() {
        FileType::NamedPipe
    } else if value.is_socket() {
        FileType::Socket
    } else if value.is_char_device() {
        FileType::CharDevice
    } else if value.is_block_device() {
        FileType::BlockDevice
    } else {
        FileType::RegularFile
    }
}
fn empty(reply: ReplyEmpty, result: io::Result<()>) {
    match result {
        Ok(()) => reply.ok(),
        Err(error) => reply.error(error.into()),
    }
}
impl Filesystem {
    pub(crate) fn new(view: Arc<View>) -> io::Result<Self> {
        let nodes = Arc::new(Nodes::new());
        let cache = Arc::new(
            crate::metadata::Cache::new(Arc::downgrade(&view), nodes.clone())
                .map_err(io::Error::other)?,
        );
        *view.cache.write() = Arc::downgrade(&cache);
        Ok(Self {
            #[cfg(test)]
            counts: Arc::new(Counts::default()),
            cache,
            view,
            nodes,
            files: Mutex::new(HashMap::new()),
            directories: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            cancelled: Cancellation::default(),
            waiting: Arc::default(),
            lock_workers: Mutex::new(Vec::new()),
        })
    }
    fn path(&self, ino: INodeNo) -> io::Result<PathBuf> {
        self.nodes.path(ino.0).ok_or_else(|| errno(libc::ENOENT))
    }
    fn child(&self, parent: INodeNo, name: &OsStr) -> io::Result<PathBuf> {
        if name == OsStr::new(".")
            || name == OsStr::new("..")
            || name.as_encoded_bytes().contains(&b'/')
        {
            return Err(errno(libc::EINVAL));
        }
        let parent = self.path(parent)?;
        Ok(if parent == Path::new(".") {
            PathBuf::from(name)
        } else {
            parent.join(name)
        })
    }
    fn register(&self, path: PathBuf, mut attr: FileAttr) -> FileAttr {
        if path == Path::new(".") {
            attr.ino = INodeNo(1);
        }
        self.nodes.register(&path, attr.ino.0);
        attr
    }
    fn entry(&self, path: PathBuf, pid: u32) -> io::Result<FileAttr> {
        let attr = self.view.metadata(&path, pid)?;
        Ok(self.register(path, attr))
    }
    fn file(&self, fh: FileHandle) -> io::Result<Arc<OpenFile>> {
        self.files
            .lock()
            .get(&fh.0)
            .cloned()
            .ok_or_else(|| errno(libc::EBADF))
    }
    fn handle(&self, file: Arc<OpenFile>) -> (FileHandle, FopenFlags) {
        let flags = if file.direct_io() {
            FopenFlags::FOPEN_DIRECT_IO
        } else {
            FopenFlags::empty()
        };
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.files.lock().insert(id, file);
        (FileHandle(id), flags)
    }
    fn moved(&self, source: &Path, destination: &Path) {
        self.nodes.moved(source, destination);
        for file in self.files.lock().values() {
            let mut path = file.path.write();
            if let Ok(tail) = path.strip_prefix(source) {
                *path = destination.join(tail);
            }
        }
    }
    /// An open file of an inode that no path names any more.
    fn unlinked(&self, ino: INodeNo) -> Option<Arc<OpenFile>> {
        self.files
            .lock()
            .values()
            .find(|file| file.ino() == ino.0)
            .cloned()
    }
    fn attr(
        &self,
        ino: INodeNo,
        fh: Option<FileHandle>,
        pid: u32,
    ) -> io::Result<(FileAttr, Duration)> {
        if let Some(fh) = fh {
            let mut attr = if let Some(file) = self.files.lock().get(&fh.0).cloned() {
                file.metadata()?
            } else if let Some(dir) = self.directories.lock().get(&fh.0).cloned() {
                attributes(&dir.backing.dir_metadata()?, ino.0)
            } else {
                return Err(errno(libc::EBADF));
            };
            attr.ino = ino;
            return Ok((attr, Duration::ZERO));
        }
        let Ok(path) = self.path(ino) else {
            // The kernel can omit the handle of a descriptor stat.
            let mut attr = self
                .unlinked(ino)
                .ok_or_else(|| errno(libc::ENOENT))?
                .metadata()?;
            attr.ino = ino;
            return Ok((attr, Duration::ZERO));
        };
        self.refresh_for_git(&path)?;
        // Arm the watch before reading attributes, so a change meanwhile cannot
        // leave an already stale result cached without a notification.
        let watched = self.watch_attributes(ino, &path);
        let Found { mut attr, project } = self.view.find(&path, pid)?;
        attr.ino = ino;
        let cacheable = project
            && match watched {
                Some(kind) => attr.kind == kind,
                None => false,
            };
        Ok((attr, if cacheable { TTL } else { Duration::ZERO }))
    }
    /// Git inspects its metadata before loading exclusions and enumerating.
    fn refresh_for_git(&self, path: &Path) -> io::Result<()> {
        if matches!(path.to_str(), Some("." | ".git" | ".git/info/exclude")) {
            self.view.refresh_exclude().map_err(|error| {
                log::warn!("refresh Git exclusions: {error}");
                errno(libc::EIO)
            })?;
        }
        Ok(())
    }
    /// Cover a path's attributes, returning the type they were covered for.
    fn watch_attributes(&self, ino: INodeNo, path: &Path) -> Option<FileType> {
        if !self.view.project_namespace(path) {
            return None;
        }
        let info = self.view.layers[0].root.symlink_metadata(path).ok()?;
        if info.is_dir() {
            // A parent watch misses changes inside a directory that alter its
            // size, timestamps and link count.
            return self
                .cache
                .watch(&self.view, ino.0, path, None)
                .then_some(FileType::Directory);
        }
        if !info.is_file() {
            return None;
        }
        let (parent_ino, parent) = self.parent(path)?;
        self.cache
            .watch(&self.view, parent_ino, parent, path.file_name())
            .then_some(FileType::RegularFile)
    }
    fn parent<'path>(&self, path: &'path Path) -> Option<(u64, &'path Path)> {
        path.file_name()?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Some((self.nodes.at(parent)?, parent))
    }
    /// Offer reuse of the kernel's pages of an unchanged project file, checked
    /// anew on every open.
    fn keeps_data(&self, ino: INodeNo, file: &OpenFile) -> bool {
        let version = (file.ino() == ino.0)
            .then(|| file.project_version(&self.view))
            .flatten();
        if let Some(version) = version
            && let path = file.path.read().clone()
            && let Some((parent_ino, parent)) = self.parent(&path)
            && let Some(name) = path.file_name()
            && self.cache.watch_data(&self.view, parent_ino, parent, name)
        {
            return self.nodes.cache_data(ino.0, version);
        }
        self.nodes.drop_version(ino.0);
        false
    }
    fn entry_reply(&self, reply: ReplyEntry, result: io::Result<FileAttr>) {
        match result {
            Ok(attr) => reply.entry(&Duration::ZERO, &attr, Generation(0)),
            Err(error) => reply.error(error.into()),
        }
    }
}
impl fuser::Filesystem for Filesystem {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Record locks stay with the kernel, which knows their owning process.
        let wanted = InitFlags::FUSE_FLOCK_LOCKS
            | InitFlags::FUSE_AUTO_INVAL_DATA
            | InitFlags::FUSE_PARALLEL_DIROPS;
        let supported = config.capabilities() & wanted;
        config
            .add_capabilities(supported)
            .map_err(|flags| io::Error::other(format!("unsupported capabilities: {flags:?}")))
    }
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        #[cfg(test)]
        self.counts.lookups.fetch_add(1, Ordering::Relaxed);
        let result = (|| {
            let path = self.child(parent, name)?;
            self.refresh_for_git(&path)?;
            let parent_path = self.path(parent)?;
            // Install the backing watch before metadata resolution. A change
            // during lookup must not fall into an unwatched interval.
            let watched = self
                .cache
                .watch(&self.view, parent.0, &parent_path, Some(name));
            Ok::<_, io::Error>((path, watched))
        })();
        let (path, watched) = match result {
            Ok(result) => result,
            Err(error) => {
                reply.error(error.into());
                return;
            }
        };
        match self.view.find(&path, req.pid()) {
            Ok(Found { attr, project }) => {
                let invariant =
                    attr.kind == FileType::RegularFile && self.view.project_namespace(&path);
                let attr = self.register(path, attr);
                // Both callers see an entry when the project contributes, even
                // when its attributes differ. Overlay-only entries do not.
                let ttl = if watched && project {
                    TTL
                } else {
                    Duration::ZERO
                };
                let attr_ttl = if invariant { ttl } else { Duration::ZERO };
                reply.entry_with_ttls(&attr_ttl, &ttl, &attr, Generation(0));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if watched && self.view.project_namespace(&path) {
                    reply.negative(&TTL);
                } else {
                    reply.error(Errno::ENOENT);
                }
            }
            Err(error) => reply.error(error.into()),
        }
    }
    fn forget(&self, _: &Request, ino: INodeNo, count: u64) {
        self.nodes.forget(ino.0, count);
    }
    fn getattr(&self, req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        #[cfg(test)]
        self.counts.attrs.fetch_add(1, Ordering::Relaxed);
        match self.attr(ino, fh, req.pid()) {
            Ok((attr, ttl)) => reply.attr(&ttl, &attr),
            Err(error) => reply.error(error.into()),
        }
    }
    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _: Option<SystemTime>,
        fh: Option<FileHandle>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        if flags.is_some() {
            reply.error(Errno::ENOTSUP);
            return;
        }
        let change = Change {
            mode,
            uid,
            gid,
            size,
            atime,
            mtime,
        };
        let result = if let Some(fh) = fh {
            self.file(fh).and_then(|file| file.set_attributes(&change))
        } else {
            match self.path(ino) {
                Ok(path) => self.view.set_attributes(&path, &change, req.pid()),
                Err(error) => self
                    .unlinked(ino)
                    .ok_or(error)
                    .and_then(|file| file.set_attributes(&change)),
            }
        };
        match result {
            Ok(mut attr) => {
                self.cache.attribute(ino.0);
                attr.ino = ino;
                reply.attr(&Duration::ZERO, &attr)
            }
            Err(error) => reply.error(error.into()),
        }
    }
    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        match self.path(ino).and_then(|path| self.view.read_link(&path)) {
            Ok(path) => reply.data(path.as_os_str().as_encoded_bytes()),
            Err(error) => reply.error(error.into()),
        }
    }
    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let result = (|| {
            let path = self.child(parent, name)?;
            self.view.mkdir(&path, mode & !umask)?;
            self.entry(path, req.pid())
        })();
        self.entry_reply(reply, result)
    }
    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        let result = (|| {
            let path = self.child(parent, name)?;
            self.view.symlink(target, &path)?;
            self.entry(path, req.pid())
        })();
        self.entry_reply(reply, result)
    }
    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        empty(
            reply,
            (|| {
                let path = self.child(parent, name)?;
                self.view.unlink(&path)?;
                self.nodes.removed(&path);
                Ok(())
            })(),
        )
    }
    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        empty(
            reply,
            (|| {
                let path = self.child(parent, name)?;
                self.view.rmdir(&path)?;
                self.nodes.removed(&path);
                Ok(())
            })(),
        )
    }
    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        empty(
            reply,
            (|| {
                let source = self.child(parent, name)?;
                let destination = self.child(newparent, newname)?;
                self.view.rename(&source, &destination, flags.bits())?;
                self.moved(&source, &destination);
                Ok(())
            })(),
        )
    }
    fn link(
        &self,
        req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let result = (|| {
            let source = self.path(ino)?;
            let destination = self.child(newparent, newname)?;
            self.view.hard_link(&source, &destination)?;
            self.entry(destination, req.pid())
        })();
        self.entry_reply(reply, result)
    }
    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        match self
            .path(ino)
            .and_then(|path| self.view.open_file(&path, flags.0, req.pid()))
        {
            Ok(file) => {
                let keep = !file.direct_io() && self.keeps_data(ino, &file);
                let (handle, mut flags) = self.handle(file);
                if keep {
                    flags |= FopenFlags::FOPEN_KEEP_CACHE;
                }
                reply.opened(handle, flags)
            }
            Err(error) => reply.error(error.into()),
        }
    }
    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let result = (|| {
            let path = self.child(parent, name)?;
            let file = self
                .view
                .create_file(&path, flags, mode & !umask, req.pid())?;
            let attr = self.register(path, file.metadata()?);
            self.nodes.drop_version(attr.ino.0);
            let (handle, flags) = self.handle(file);
            Ok::<_, io::Error>((attr, handle, flags))
        })();
        match result {
            Ok((attr, handle, flags)) => {
                reply.created(&Duration::ZERO, &attr, Generation(0), handle, flags)
            }
            Err(error) => reply.error(error.into()),
        }
    }
    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        #[cfg(test)]
        self.counts.reads.fetch_add(1, Ordering::Relaxed);
        match self
            .file(fh)
            .and_then(|file| file.read(offset, size as usize))
        {
            Ok(data) => reply.data(&data),
            Err(error) => reply.error(error.into()),
        }
    }
    fn write(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.file(fh).and_then(|file| file.write(offset, data)) {
            Ok(count) => reply.written(count as u32),
            Err(error) => reply.error(error.into()),
        }
    }
    fn flush(&self, _: &Request, _: INodeNo, fh: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        empty(reply, self.file(fh).and_then(|file| file.flush()))
    }
    fn fsync(&self, _: &Request, _: INodeNo, fh: FileHandle, data_only: bool, reply: ReplyEmpty) {
        empty(reply, self.file(fh).and_then(|file| file.fsync(data_only)))
    }
    fn release(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        empty(
            reply,
            self.files
                .lock()
                .remove(&fh.0)
                .ok_or_else(|| errno(libc::EBADF))
                .and_then(|file| file.release()),
        )
    }
    fn opendir(&self, _: &Request, ino: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        let result = (|| {
            self.view.refresh_exclude().map_err(|error| {
                log::warn!("refresh Git exclusions: {error}");
                errno(libc::EIO)
            })?;
            let path = self.path(ino)?;
            let parts = self.view.resolve(&path)?;
            let part = parts.last().expect("nonempty resolution");
            let backing = self.view.layers[part.layer].root.open_dir(&path)?;
            let entries = self
                .view
                .entries(&path)?
                .into_iter()
                .map(|entry| (entry.name, kind(entry.kind)))
                .collect();
            let handle = self.next.fetch_add(1, Ordering::Relaxed);
            self.directories
                .lock()
                .insert(handle, Arc::new(Directory { entries, backing }));
            Ok::<_, io::Error>(FileHandle(handle))
        })();
        match result {
            Ok(handle) => reply.opened(handle, FopenFlags::empty()),
            Err(error) => reply.error(error.into()),
        }
    }
    fn readdir(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let Some(directory) = self.directories.lock().get(&fh.0).cloned() else {
            reply.error(Errno::EBADF);
            return;
        };
        for (index, (name, kind)) in directory
            .entries
            .iter()
            .enumerate()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        {
            if reply.add(INodeNo(UNKNOWN_INODE), index as u64 + 1, *kind, name) {
                break;
            }
        }
        reply.ok()
    }
    fn releasedir(&self, _: &Request, _: INodeNo, fh: FileHandle, _: OpenFlags, reply: ReplyEmpty) {
        empty(
            reply,
            self.directories
                .lock()
                .remove(&fh.0)
                .map(|_| ())
                .ok_or_else(|| errno(libc::EBADF)),
        )
    }
    fn fsyncdir(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        data_only: bool,
        reply: ReplyEmpty,
    ) {
        let directory = self.directories.lock().get(&fh.0).cloned();
        empty(
            reply,
            directory
                .ok_or_else(|| errno(libc::EBADF))
                .and_then(|directory| {
                    // A directory capability can be O_PATH, which cannot be
                    // synchronized. Open a readable description through it.
                    let file = directory.backing.open(".")?.into_std();
                    let synchronized = if data_only {
                        rustix::fs::fdatasync(&file)
                    } else {
                        rustix::fs::fsync(&file)
                    }
                    .map_err(Into::into);
                    crate::file::finish_io(synchronized, crate::file::close_native(file))
                }),
        )
    }
    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        match rustix::fs::fstatfs(&self.view.layers[0].root) {
            Ok(stat) => reply.statfs(
                stat.f_blocks,
                stat.f_bfree,
                stat.f_bavail,
                stat.f_files,
                stat.f_ffree,
                stat.f_bsize as u32,
                stat.f_namelen as u32,
                stat.f_frsize as u32,
            ),
            Err(error) => reply.error(Errno::from_i32(error.raw_os_error())),
        }
    }
    fn setxattr(
        &self,
        _: &Request,
        _: INodeNo,
        _: &OsStr,
        _: &[u8],
        _: i32,
        _: u32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::NO_XATTR);
    }
    fn getxattr(&self, _: &Request, _: INodeNo, _: &OsStr, _: u32, reply: ReplyXattr) {
        reply.error(Errno::NO_XATTR);
    }
    fn listxattr(&self, _: &Request, _: INodeNo, size: u32, reply: ReplyXattr) {
        if size == 0 {
            reply.size(0);
        } else {
            reply.data(&[]);
        }
    }
    fn removexattr(&self, _: &Request, _: INodeNo, _: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::NO_XATTR);
    }
    fn mknod(&self, _: &Request, _: INodeNo, _: &OsStr, _: u32, _: u32, _: u32, reply: ReplyEntry) {
        reply.error(Errno::ENOTSUP);
    }
    fn setlk(
        &self,
        req: &Request,
        _: INodeNo,
        fh: FileHandle,
        _: LockOwner,
        _: u64,
        _: u64,
        typ: i32,
        _: u32,
        sleep: bool,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        if flags != FUSE_LK_FLOCK {
            reply.error(Errno::EINVAL);
            return;
        }
        let file = match self.file(fh) {
            Ok(file) => file,
            Err(error) => {
                reply.error(error.into());
                return;
            }
        };
        let blocked = |result: &io::Result<()>| matches!(result, Err(error) if error.kind() == io::ErrorKind::WouldBlock);
        let result = file.lock(typ);
        if !sleep || !blocked(&result) {
            empty(reply, result);
            return;
        }
        let request = req.unique().0;
        let cancelled = self.cancelled.child();
        {
            let mut waiting = self.waiting.lock();
            if let Some(at) = waiting.early.iter().position(|early| *early == request) {
                waiting.early.remove(at);
                reply.error(Errno::EINTR);
                return;
            }
            waiting.locks.insert(request, cancelled.clone());
        }
        // A blocked lock must not occupy a dispatcher that processes the
        // matching unlock. All workers are cancelled and joined on teardown.
        let waiting = self.waiting.clone();
        let worker = std::thread::Builder::new()
            .name("overlay-lock".into())
            .spawn(move || {
                let mut result = file.lock(typ);
                while blocked(&result) {
                    if cancelled.wait(Duration::from_millis(10)) {
                        result = Err(errno(libc::EINTR));
                        break;
                    }
                    result = file.lock(typ);
                }
                waiting.lock().locks.remove(&request);
                empty(reply, result);
            });
        match worker {
            Ok(worker) => {
                let mut workers = self.lock_workers.lock();
                let mut index = 0;
                while index < workers.len() {
                    if workers[index].is_finished() {
                        // A completed reply has no remaining caller to report a panic to.
                        let _ = workers.swap_remove(index).join();
                    } else {
                        index += 1;
                    }
                }
                workers.push(worker);
            }
            // Dropping its reply sent the native EIO.
            Err(_) => {
                self.waiting.lock().locks.remove(&request);
            }
        }
    }
    fn interrupt(&self, _: &Request, unique: RequestId) {
        let mut waiting = self.waiting.lock();
        if let Some(lock) = waiting.locks.get(&unique.0) {
            lock.cancel();
            return;
        }
        // Another dispatcher may be about to make this request wait.
        if waiting.early.len() >= EARLY_INTERRUPTS {
            waiting.early.pop_front();
        }
        waiting.early.push_back(unique.0);
    }
    fn fallocate(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        empty(
            reply,
            self.file(fh)
                .and_then(|file| file.allocate(offset, length, mode)),
        )
    }
    fn lseek(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: i64,
        whence: i32,
        reply: ReplyLseek,
    ) {
        match self.file(fh).and_then(|file| file.seek(offset, whence)) {
            Ok(offset) => reply.offset(offset),
            Err(error) => reply.error(error.into()),
        }
    }
    fn ioctl(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        _: IoctlFlags,
        command: u32,
        argument: u64,
        input: &[u8],
        output_size: u32,
        reply: ReplyIoctl,
    ) {
        match self
            .file(fh)
            .and_then(|file| file.ioctl(command, argument, input, output_size))
        {
            Ok((result, data)) => reply.ioctl(result, &data),
            Err(error) => reply.error(error.into()),
        }
    }
}
impl Drop for Filesystem {
    fn drop(&mut self) {
        self.cancelled.cancel();
        // Best-effort teardown after native unmount; there is no live request
        // owner to receive a worker panic once the filesystem is destroyed.
        for worker in self.lock_workers.get_mut().drain(..) {
            let _ = worker.join();
        }
    }
}
