use super::*;
use crate::config::{Selection, Source};
use std::fs;

struct Mount {
    session: Option<fuser::BackgroundSession>,
    temp: tempfile::TempDir,
    view: Arc<View>,
    counts: Arc<crate::filesystem::Counts>,
    cache: Arc<Cache>,
}
impl Drop for Mount {
    fn drop(&mut self) {
        if let Some(mut session) = self.session.take() {
            // A process that another test is starting can hold an inherited
            // descriptor of this mount until it executes.
            let deadline = Instant::now() + Duration::from_secs(5);
            while let Err(error) = session.unmount() {
                assert!(Instant::now() < deadline, "{error}");
                thread::sleep(Duration::from_millis(10));
            }
            session.join().unwrap();
        }
    }
}
impl Mount {
    fn target(&self) -> PathBuf {
        self.view.layers[0].path.clone()
    }
    fn project(&self) -> &Dir {
        &self.view.layers[0].root
    }
    /// Kernel requests made by an operation.
    fn requests(&self, operation: impl FnOnce()) -> (u64, u64, u64) {
        let read = || {
            (
                self.counts.lookups.load(Ordering::Relaxed),
                self.counts.attrs.load(Ordering::Relaxed),
                self.counts.reads.load(Ordering::Relaxed),
            )
        };
        let before = read();
        operation();
        let after = read();
        (after.0 - before.0, after.1 - before.1, after.2 - before.2)
    }
}
fn open(glob: &str) -> (tempfile::TempDir, Arc<View>) {
    fs::create_dir_all(".tmp").unwrap();
    let temp = tempfile::tempdir_in(".tmp").unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    for directory in ["project/src", "source"] {
        fs::create_dir_all(root.join(directory)).unwrap();
    }
    fs::write(root.join("project/plain"), b"base").unwrap();
    fs::write(root.join("project/src/file"), b"data").unwrap();
    let view = View::open(&Selection {
        root: root.clone(),
        project: "project".into(),
        target: root.join("project"),
        markers: vec![],
        sources: vec![Source {
            name: "source".into(),
            path: root.join("source"),
            glob: glob.into(),
        }],
    })
    .unwrap();
    (temp, Arc::new(view))
}
fn mounted(glob: &str) -> Mount {
    let (temp, view) = open(glob);
    let filesystem = crate::filesystem::Filesystem::new(view.clone()).unwrap();
    let counts = filesystem.counts.clone();
    let cache = filesystem.cache.clone();
    let session =
        fuser::Session::new(filesystem, &view.layers[0].path, &fuser::Config::default()).unwrap();
    cache.bind(session.notifier());
    Mount {
        session: Some(session.spawn().unwrap()),
        temp,
        view,
        counts,
        cache,
    }
}
fn before_timeout(mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while !check() {
        assert!(
            Instant::now() < deadline,
            "metadata was not invalidated before its one-second timeout"
        );
        thread::sleep(Duration::from_millis(1));
    }
}
fn eventually(mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(Instant::now() < deadline, "condition never held");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn native_kernel_caches_project_metadata_and_negative_entries() {
    let mount = mounted("docs/**");
    let target = mount.target();
    fs::metadata(target.join("plain")).unwrap();
    assert_eq!(
        mount.requests(|| {
            for _ in 0..100 {
                assert_eq!(fs::metadata(target.join("plain")).unwrap().len(), 4);
            }
        }),
        (0, 0, 0)
    );
    let missing = mount.requests(|| {
        for _ in 0..100 {
            assert_eq!(
                fs::metadata(target.join("missing")).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
    });
    assert_eq!(missing.0, 1);
    // Future overlay paths never acquire negative/attribute timeouts.
    let future = mount.requests(|| {
        for _ in 0..10 {
            assert!(fs::metadata(target.join("docs")).is_err());
        }
    });
    assert_eq!(future.0, 10);
}

#[test]
fn directory_attributes_are_cached_while_the_directory_itself_is_watched() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let mount = mounted("AGENTS.md");
    let source = mount.target().join("src");
    fs::metadata(&source).unwrap();
    fs::metadata(&source).unwrap();
    assert_eq!(
        mount.requests(|| {
            for _ in 0..50 {
                fs::metadata(&source).unwrap();
            }
        }),
        (0, 0, 0)
    );
    // The mount root can always gain a contribution.
    let root = mount.requests(|| {
        for _ in 0..5 {
            fs::metadata(mount.target()).unwrap();
        }
    });
    assert_eq!(root.1, 5);
    let links = fs::metadata(&source).unwrap().nlink();
    mount.project().create_dir("src/child").unwrap();
    before_timeout(|| fs::metadata(&source).unwrap().nlink() == links + 1);
    mount
        .project()
        .set_permissions(
            "src",
            cap_std::fs::Permissions::from_std(fs::Permissions::from_mode(0o700)),
        )
        .unwrap();
    before_timeout(|| fs::metadata(&source).unwrap().permissions().mode() & 0o777 == 0o700);
}

#[test]
fn unchanged_project_data_is_reused_across_opens_and_changes_are_seen() {
    // A broad glob leaves attributes uncached but the data reusable.
    for glob in ["**/*", "AGENTS.md"] {
        let mount = mounted(glob);
        let file = mount.target().join("src/file");
        assert_eq!(fs::read(&file).unwrap(), b"data");
        assert_eq!(fs::read(&file).unwrap(), b"data");
        let reused = mount.requests(|| {
            for _ in 0..20 {
                assert_eq!(fs::read(&file).unwrap(), b"data");
            }
        });
        assert_eq!(reused.2, 0, "{glob}");
        // Same size, and a restored modification time.
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        mount.project().write("src/file", b"DATA").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"DATA", "{glob}");
        // A descriptor kept open sees a change announced by its directory.
        let held = fs::File::open(&file).unwrap();
        let mut bytes = [0; 4];
        std::os::unix::fs::FileExt::read_exact_at(&held, &mut bytes, 0).unwrap();
        mount.project().write("src/file", b"next").unwrap();
        before_timeout(|| {
            std::os::unix::fs::FileExt::read_exact_at(&held, &mut bytes, 0).unwrap();
            &bytes == b"next"
        });
        // A write through the mount and a replacement are seen as well.
        fs::write(&file, b"written through").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"written through");
        mount.project().write("src/new", b"replaced").unwrap();
        mount
            .project()
            .rename("src/new", mount.project(), "src/file")
            .unwrap();
        before_timeout(|| fs::read(&file).unwrap() == b"replaced");
        if glob == "**/*" {
            // A later contribution turns the file into a merged one.
            fs::create_dir(mount.temp.path().join("source/src")).unwrap();
            fs::write(mount.temp.path().join("source/src/file"), b"+overlay").unwrap();
            mount.view.refresh_paths().unwrap();
            assert_eq!(fs::read(&file).unwrap(), b"replaced+overlay");
        }
    }
}

#[test]
fn native_backing_events_invalidate_missing_attributes_and_names() {
    use std::os::unix::fs::PermissionsExt;
    let mount = mounted("docs/**");
    let target = mount.target();
    let backing = mount.project();
    assert_eq!(
        fs::metadata(target.join("missing")).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    backing.write("missing", b"one").unwrap();
    before_timeout(|| fs::metadata(target.join("missing")).is_ok_and(|info| info.len() == 3));
    backing.write("missing", b"longer").unwrap();
    before_timeout(|| fs::metadata(target.join("missing")).is_ok_and(|info| info.len() == 6));
    backing
        .set_permissions(
            "missing",
            cap_std::fs::Permissions::from_std(fs::Permissions::from_mode(0o600)),
        )
        .unwrap();
    before_timeout(|| {
        fs::metadata(target.join("missing"))
            .is_ok_and(|info| info.permissions().mode() & 0o777 == 0o600)
    });
    backing.rename("missing", backing, "renamed").unwrap();
    before_timeout(|| fs::metadata(target.join("missing")).is_err());
    assert_eq!(fs::metadata(target.join("renamed")).unwrap().len(), 6);
    backing.remove_file("renamed").unwrap();
    before_timeout(|| fs::metadata(target.join("renamed")).is_err());
    // Paths beneath a directory moved away lose their coverage.
    assert_eq!(fs::read(target.join("src/file")).unwrap(), b"data");
    backing.rename("src", backing, "moved").unwrap();
    before_timeout(|| fs::metadata(target.join("src/file")).is_err());
    before_timeout(|| fs::read(target.join("moved/file")).is_ok_and(|data| data == b"data"));
}

#[test]
fn mutations_invalidate_their_paths_and_leave_the_rest_cached() {
    let mount = mounted("AGENTS.md");
    let target = mount.target();
    fs::write(target.join("other"), b"x").unwrap();
    thread::sleep(Duration::from_millis(100));
    for name in ["plain", "src/file", "other"] {
        fs::metadata(target.join(name)).unwrap();
        fs::metadata(target.join(name)).unwrap();
    }
    fs::remove_file(target.join("other")).unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        mount.requests(|| {
            fs::metadata(target.join("src/file")).unwrap();
        }),
        (0, 0, 0)
    );
    assert!(fs::metadata(target.join("other")).is_err());
}

#[test]
fn watches_are_recycled_and_names_are_bounded() {
    let (temp, view) = open("docs/**/*.md");
    let nodes = Arc::new(Nodes::new());
    let cache = Cache::new(Arc::downgrade(&view), nodes.clone()).unwrap();
    let watch = |ino: u64, path: &str, name: &str| {
        cache.watch(&view, ino, Path::new(path), Some(OsStr::new(name)))
    };
    assert!(watch(1, ".", "native"));
    assert!(!view.project_namespace(Path::new("docs")));
    for n in 0..1023 {
        assert!(watch(1, ".", &format!("missing-{n}")));
    }
    assert!(!watch(1, ".", "over-budget"));
    assert!(cache.watch(&view, 1, Path::new("."), None));
    for directory in cache.shared.state.lock().directories.values_mut() {
        for expires in directory.entries.values_mut() {
            *expires = Instant::now() - Duration::from_secs(1);
        }
    }
    assert!(watch(1, ".", "over-budget"));
    // Every inode of one backing directory shares its watch.
    assert!(watch(2, ".", "alias"));
    assert_eq!(cache.shared.state.lock().directories.len(), 1);
    // Only a directory the project has can be covered.
    assert!(!watch(3, "absent", "name"));
    assert!(cache.watch_data(&view, 2, Path::new("."), OsStr::new("data")));
    for directory in cache.shared.state.lock().directories.values_mut() {
        directory
            .data
            .extend((0..ENTRY_LIMIT).map(|n| OsString::from(format!("data-{n}"))));
    }
    assert!(cache.watch_data(&view, 2, Path::new("."), OsStr::new("data")));
    assert!(!cache.watch_data(&view, 2, Path::new("."), OsStr::new("one-more")));
    for n in 0..255 {
        let path = format!("dir-{n}");
        fs::create_dir(temp.path().join("project").join(&path)).unwrap();
        nodes.register(Path::new(&path), n + 10);
        assert!(watch(n + 10, &path, "missing"));
    }
    // The first directory past the limit frees the least recently used one.
    assert!(watch(1, ".", "recent"));
    fs::create_dir(temp.path().join("project/overflow")).unwrap();
    assert!(!watch(900, "overflow", "missing"));
    eventually(|| watch(900, "overflow", "missing"));
    let state = cache.shared.state.lock();
    assert_eq!(state.directories.len(), WATCH_LIMIT);
    assert!(state.parents.contains_key(&1) && !state.parents.contains_key(&10));
}

#[test]
fn lost_events_pause_caching_until_watches_are_rebuilt() {
    let mount = mounted("AGENTS.md");
    let target = mount.target();
    assert_eq!(fs::read(target.join("src/file")).unwrap(), b"data");
    fs::metadata(target.join("plain")).unwrap();
    let inbox = mount.cache.shared.inbox.clone();
    let generation = inbox.inbox.lock().generation;
    let rescan = notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
    inbox.event(generation, Ok(rescan));
    eventually(|| !inbox.paused.load(Ordering::Acquire));
    assert_eq!(inbox.inbox.lock().generation, generation + 1);
    // The rebuilt watches announce changes; the retired watcher is ignored.
    mount.project().write("plain", b"changed").unwrap();
    before_timeout(|| fs::metadata(target.join("plain")).unwrap().len() == 7);
    inbox.event(generation, Err(notify::Error::generic("retired")));
    assert!(mount.view.take_cache_warning().is_none());
    // A bounded number of names waits for the worker.
    let mut event = notify::Event::new(EventKind::Create(notify::event::CreateKind::File));
    for n in 0..=EVENT_LIMIT {
        event = event.add_path(PathBuf::from(format!("/proc/self/fd/0/{n}")));
    }
    inbox.event(generation + 1, Ok(event));
    eventually(|| inbox.inbox.lock().generation == generation + 2);
    eventually(|| !inbox.paused.load(Ordering::Acquire));
    let cached = mount.requests(|| {
        fs::metadata(target.join("src/file")).unwrap();
        fs::metadata(target.join("src/file")).unwrap();
        fs::metadata(target.join("src/file")).unwrap();
    });
    assert!(cached.0 <= 2, "caching resumed: {cached:?}");
    // A directory replaced meanwhile loses its coverage.
    let backing = mount.project();
    fs::metadata(target.join("src/file")).unwrap();
    backing.rename("src", backing, "away").unwrap();
    backing.create_dir("src").unwrap();
    let generation = inbox.inbox.lock().generation;
    let rescan = notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
    inbox.event(generation, Ok(rescan));
    before_timeout(|| fs::metadata(target.join("src/file")).is_err());
}

#[test]
fn a_watcher_failure_disables_caching_and_is_reported_once() {
    let (_temp, view) = open("AGENTS.md");
    let cache = Cache::new(Arc::downgrade(&view), Arc::new(Nodes::new())).unwrap();
    let watch = || cache.watch(&view, 1, Path::new("."), Some(OsStr::new("name")));
    assert!(watch());
    let inbox = &cache.shared.inbox;
    inbox.event(0, Err(notify::Error::generic("controlled failure")));
    eventually(|| !watch());
    let mut warning = None;
    eventually(|| {
        warning = warning.take().or_else(|| cache.warning());
        warning.is_some()
    });
    let warning = warning.unwrap();
    assert!(warning.to_string().starts_with("disable metadata caching:"));
    assert!(matches!(warning, Error::Context { source, .. } if matches!(*source, Error::Watch(_))));
    cache.shared.disable(Error::Invalid("second".into()));
    assert!(cache.warning().is_none());
}

#[test]
fn saturated_queues_fall_back_to_a_full_flush() {
    let (_temp, view) = open("AGENTS.md");
    let cache = Cache::new(Arc::downgrade(&view), Arc::new(Nodes::new())).unwrap();
    // Holding the state keeps the worker from draining what is queued.
    let state = cache.shared.state.lock();
    cache.flush();
    eventually(|| !cache.shared.inbox.inbox.lock().flush);
    for n in 0..=QUEUE_LIMIT as u64 {
        cache.attribute(n);
        cache.changed(vec![PathBuf::from(format!("{n}"))]);
    }
    cache.changed(vec![]);
    let inbox = cache.shared.inbox.inbox.lock();
    assert!(inbox.flush);
    assert_eq!(
        (inbox.attributes.len(), inbox.changed.len()),
        (QUEUE_LIMIT, QUEUE_LIMIT)
    );
    drop(inbox);
    drop(state);
    eventually(|| cache.shared.inbox.inbox.lock().idle());
}

#[test]
fn event_kinds_map_to_what_they_make_stale() {
    use notify::event::{AccessKind, CreateKind, DataChange, MetadataKind, RemoveKind, RenameMode};
    let changes = |kind| {
        let mut changes = Changes::default();
        changes.add(kind);
        (
            changes.created,
            changes.removed,
            changes.written,
            changes.attributes,
        )
    };
    for (kind, expected) in [
        (
            EventKind::Access(AccessKind::Any),
            (false, false, false, false),
        ),
        (
            EventKind::Create(CreateKind::Any),
            (true, false, false, false),
        ),
        (
            EventKind::Remove(RemoveKind::Any),
            (false, true, false, false),
        ),
        (
            EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
            (false, true, false, false),
        ),
        (
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            (false, false, true, false),
        ),
        (
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            (false, false, false, true),
        ),
        (EventKind::Any, (false, false, true, false)),
    ] {
        assert_eq!(changes(kind), expected, "{kind:?}");
    }
}
