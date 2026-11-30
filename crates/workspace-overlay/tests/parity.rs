//! Mounted behavior that programs depend on, exercised through real processes.
use std::{
    fs,
    io::{Read, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use workspace_overlay::{
    Mounted,
    config::{Selection, Source},
    view::View,
};

struct Fixture {
    mounted: Mounted,
    view: Arc<View>,
    project: PathBuf,
    overlay: PathBuf,
    /// The project beneath its mount.
    backing: cap_std::fs::Dir,
    _temp: tempfile::TempDir,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // A process that another test is starting can hold an inherited
        // descriptor of this mount until it executes.
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Err(error) = self.mounted.unmount() {
            assert!(Instant::now() < deadline, "{error}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
fn fixture(files: &[(&str, &[u8])]) -> Fixture {
    fs::create_dir_all(".tmp").unwrap();
    let temp = tempfile::tempdir_in(".tmp").unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    for (name, data) in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    let (project, overlay) = (root.join("project"), root.join("overlay"));
    for directory in [&project, &overlay] {
        fs::create_dir_all(directory).unwrap();
    }
    let backing =
        cap_std::fs::Dir::open_ambient_dir(&project, cap_std::ambient_authority()).unwrap();
    let view = Arc::new(
        View::open(&Selection {
            root,
            project: "project".into(),
            target: project.clone(),
            markers: vec![],
            sources: vec![Source {
                name: "overlay".into(),
                path: overlay.clone(),
                glob: "**/*".into(),
            }],
        })
        .unwrap(),
    );
    let mounted = view.mount().unwrap();
    Fixture {
        mounted,
        view,
        project,
        overlay,
        backing,
        _temp: temp,
    }
}
fn executable(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn files_of_both_layers_can_be_executed() {
    let mount = fixture(&[
        ("project/tool.sh", b"#!/bin/sh\necho project\n"),
        ("overlay/skill/run.sh", b"#!/bin/sh\necho overlay\n"),
    ]);
    for (name, expected) in [("tool.sh", "project\n"), ("skill/run.sh", "overlay\n")] {
        let path = mount.project.join(name);
        executable(&path);
        let output = Command::new(&path).output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
    // Written by another process: a descriptor of this one could be inherited
    // by what a concurrent test starts, and keep the file busy.
    assert!(
        Command::new("cp")
            .arg("/bin/true")
            .arg(mount.project.join("binary"))
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new(mount.project.join("binary"))
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn enumeration_reports_names_that_no_reader_skips() {
    let mount = fixture(&[("project/a", b""), ("overlay/b/c", b"")]);
    let directory = fs::File::open(&mount.project).unwrap();
    let mut buffer = [0u8; 4096];
    let mut names = Vec::new();
    loop {
        // SAFETY: the buffer outlives the call and its length is exact.
        let count = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                directory.as_raw_fd(),
                buffer.as_mut_ptr(),
                buffer.len(),
            )
        };
        assert!(count >= 0);
        if count == 0 {
            break;
        }
        let mut at = 0;
        while at < count as usize {
            let inode = u64::from_ne_bytes(buffer[at..at + 8].try_into().unwrap());
            let length = u16::from_ne_bytes(buffer[at + 16..at + 18].try_into().unwrap());
            let name = &buffer[at + 19..at + usize::from(length)];
            let name = &name[..name.iter().position(|byte| *byte == 0).unwrap()];
            // Several readers treat inode zero as a deleted entry.
            assert_ne!(inode, 0);
            names.push((String::from_utf8(name.to_vec()).unwrap(), buffer[at + 18]));
            at += usize::from(length);
        }
    }
    assert_eq!(
        names,
        [("a".into(), libc::DT_REG), ("b".into(), libc::DT_DIR)]
    );
}

#[test]
fn an_open_file_keeps_its_attributes_after_rename_and_removal() {
    let mount = fixture(&[("project/dir/file", b"data")]);
    let path = mount.project.join("dir/file");
    let mut file = fs::File::options()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    fs::rename(mount.project.join("dir"), mount.project.join("moved")).unwrap();
    file.write_all(b"longer").unwrap();
    assert_eq!(file.metadata().unwrap().len(), 6);
    assert_eq!(
        fs::read(mount.project.join("moved/file")).unwrap(),
        b"longer"
    );
    fs::remove_file(mount.project.join("moved/file")).unwrap();
    let info = file.metadata().unwrap();
    assert_eq!((info.len(), info.nlink()), (6, 0));
    // fchmod reaches the server without a handle.
    file.set_permissions(fs::Permissions::from_mode(0o640))
        .unwrap();
    assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o640);
    let mut text = String::new();
    file.rewind().unwrap();
    file.read_to_string(&mut text).unwrap();
    assert_eq!(text, "longer");
}

#[test]
fn a_source_renamed_outside_the_mount_is_reached_by_its_new_name() {
    let mount = fixture(&[("overlay/old.txt", b"same file")]);
    let held = fs::File::open(mount.project.join("old.txt")).unwrap();
    fs::rename(mount.overlay.join("old.txt"), mount.overlay.join("new.txt")).unwrap();
    mount.view.refresh_paths().unwrap();
    assert_eq!(
        fs::read(mount.project.join("new.txt")).unwrap(),
        b"same file"
    );
    assert!(fs::read(mount.project.join("old.txt")).is_err());
    drop(held);
}

#[test]
fn times_before_1970_are_kept_and_leave_the_mount_running() {
    let mount = fixture(&[("project/old", b""), ("overlay/old-overlay", b"")]);
    for name in ["old", "old-overlay"] {
        let path = std::ffi::CString::new(mount.project.join(name).as_os_str().as_bytes()).unwrap();
        let times = [
            libc::timespec {
                tv_sec: -2,
                tv_nsec: 200_000_000,
            },
            libc::timespec {
                tv_sec: -1_000_000_000,
                tv_nsec: 0,
            },
        ];
        // SAFETY: path and times are valid for the call.
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) },
            0
        );
        let info = fs::metadata(mount.project.join(name)).unwrap();
        assert_eq!((info.atime(), info.atime_nsec()), (-2, 200_000_000));
        assert_eq!((info.mtime(), info.mtime_nsec()), (-1_000_000_000, 0));
    }
}

#[test]
fn extended_attributes_and_special_files_are_unsupported_without_side_effects() {
    let mount = fixture(&[("project/file", b"")]);
    let path = std::ffi::CString::new(mount.project.join("file").as_os_str().as_bytes()).unwrap();
    let name = c"user.test";
    let code = || std::io::Error::last_os_error().raw_os_error().unwrap();
    // SAFETY: every pointer is a live C string or a buffer of the given length.
    unsafe {
        assert_eq!(
            libc::setxattr(path.as_ptr(), name.as_ptr(), name.as_ptr().cast(), 1, 0),
            -1
        );
        assert_eq!(code(), libc::ENODATA);
        assert_eq!(
            libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0),
            -1
        );
        assert_eq!(code(), libc::ENODATA);
        assert_eq!(libc::removexattr(path.as_ptr(), name.as_ptr()), -1);
        assert_eq!(code(), libc::ENODATA);
        let mut list = [0u8; 64];
        assert_eq!(libc::listxattr(path.as_ptr(), std::ptr::null_mut(), 0), 0);
        assert_eq!(
            libc::listxattr(path.as_ptr(), list.as_mut_ptr().cast(), list.len()),
            0
        );
        let fifo =
            std::ffi::CString::new(mount.project.join("fifo").as_os_str().as_bytes()).unwrap();
        assert_eq!(libc::mkfifo(fifo.as_ptr(), 0o600), -1);
        assert_eq!(code(), libc::ENOTSUP);
    }
    assert!(!mount.project.join("fifo").exists());
}

#[test]
fn a_process_waiting_for_a_lock_gets_it_or_can_be_stopped() {
    let mount = fixture(&[
        ("project/plain", b""),
        ("project/AGENTS.md", b"project\n"),
        ("overlay/AGENTS.md", b"overlay\n"),
    ]);
    for name in ["plain", "AGENTS.md"] {
        let path = mount.project.join(name);
        let held = fs::File::options().write(true).open(&path).unwrap();
        held.lock().unwrap();
        let wait = || {
            let child = Command::new("flock")
                .arg(&path)
                .arg("true")
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            std::thread::sleep(Duration::from_millis(150));
            child
        };
        let mut stopped = wait();
        assert!(stopped.try_wait().unwrap().is_none(), "{name}");
        // SAFETY: the child has not been waited for.
        unsafe { libc::kill(stopped.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = stopped.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                held.unlock().unwrap();
                stopped.wait().unwrap();
                panic!("{name}: a waiting process outlived its signal");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        let mut granted = wait();
        assert!(granted.try_wait().unwrap().is_none());
        held.unlock().unwrap();
        assert!(granted.wait().unwrap().success());
    }
}

#[test]
fn record_locks_belong_to_processes() {
    let mount = fixture(&[("project/database", b"")]);
    let path = mount.project.join("database");
    let open = || {
        fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap()
    };
    let lock = libc::flock {
        l_type: libc::F_WRLCK as i16,
        l_whence: libc::SEEK_SET as i16,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    let (first, second) = (open(), open());
    for file in [&first, &second] {
        // SAFETY: the descriptor is open and the lock initialized.
        assert_eq!(
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) },
            0
        );
    }
}

#[test]
fn shell_redirection_replaces_a_marked_document_without_a_tail() {
    let mount = fixture(&[
        ("project/AGENTS.md", b"a long project section\n"),
        ("overlay/AGENTS.md", b"overlay\n"),
    ]);
    let document = fs::read_to_string(mount.project.join("AGENTS.md")).unwrap();
    let shorter = document.replace("a long project section", "p");
    for script in [
        "printf %s \"$1\" > AGENTS.md",
        "(printf %s \"$1\") > AGENTS.md",
    ] {
        let status = Command::new("sh")
            .current_dir(&mount.project)
            .args(["-c", script, "sh", &shorter])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(mount.backing.read("AGENTS.md").unwrap(), b"p\n");
        assert_eq!(
            fs::read(mount.overlay.join("AGENTS.md")).unwrap(),
            b"overlay\n"
        );
    }
}

#[test]
fn a_project_file_over_an_overlay_directory_is_the_only_conflict() {
    let mount = fixture(&[
        ("project/clash", b"file"),
        ("project/fine", b"fine"),
        ("overlay/clash/nested", b""),
        ("overlay/only", b"only"),
    ]);
    let path = mount.overlay.with_file_name("exclude");
    let exclude = workspace_overlay::gitexclude::Exclude::at(&path).unwrap();
    mount.view.attach_exclude(exclude, |_| Ok(())).unwrap();
    let patterns = fs::read_to_string(&path).unwrap();
    assert!(patterns.contains("\n/only\n") && !patterns.contains("clash"));
    assert_eq!(
        fs::metadata(mount.project.join("clash"))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EIO)
    );
    let mut names: Vec<_> = fs::read_dir(&mount.project)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["clash", "fine", "only"]);
    assert_eq!(fs::read(mount.project.join("fine")).unwrap(), b"fine");
    mount.view.close_exclude().unwrap();
}

#[test]
fn collision_notice_is_stable_for_every_reader() {
    let mount = fixture(&[("project/logo", b"\0"), ("overlay/logo", b"text")]);
    let text = fs::read_to_string(mount.project.join("logo")).unwrap();
    assert!(text.starts_with("workspace-overlay cannot show \"logo\".\n"));
    assert!(text.contains("(project, binary)") && text.contains("(overlay, text)"));
    assert_eq!(
        fs::metadata(mount.project.join("logo")).unwrap().len(),
        text.len() as u64
    );
    let file = fs::File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(mount.project.join("logo"))
        .unwrap();
    assert!(file.set_len(0).is_err());
}
