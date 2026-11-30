---
created_on: 2026-10-14 20:15
last_modified: 2026-11-30 15:00
status: current
---

# Native FUSE patches

This directory contains fuser 0.18.0 from the Cargo registry, under its retained MIT license. The original crate archive SHA-256 is `b82b6597d216503555ead6b358f341ef748869bf5c6fbae6a0cb9dd231baecfd`.

Workspace Overlay requires ordinary unmount failures to remain recoverable. The pure Rust unmount helper uses `fusermount -u --` with native pathname bytes, reports a failed helper status, and omits lazy or forced detach. Mount handles are retained after failed explicit unmounts. `BackgroundSession::unmount(&mut self)` exposes a retryable operation before joining the server thread.

The filesystem trait's `setlk` receives the kernel's raw lock flags, including `FUSE_LK_FLOCK`; the low-level dispatcher forwards them without discarding their identity. This lets the overlay distinguish native `flock` locks from POSIX record locks. The `ioctl` trait method similarly receives the native argument value, so pointer-free operations retain their actual numeric argument. The corresponding ioctl example follows the extended signature.

`ReplyEntry::negative` emits a native negative entry with inode zero, generation zero, an explicit entry TTL, and zero attribute TTL. The ABI's integer-only `fuse_attr` derives `Default` to initialize its unused fields. Caller-invariant missing project paths can therefore use the kernel's actual negative-entry cache while caller-dependent paths remain uncached.

`Filesystem::interrupt` receives `FUSE_INTERRUPT` notices, which carry no user ID and which upstream answers with `ENOSYS` and thereby turns off for the connection. A process waiting for a lock can then be signalled instead of staying unkillable until the lock is free.

`is_mounted` reads `POLLERR` on the device as the end of the connection; 0.18.0 had the test inverted, so a session unmounted by someone else tried to unmount the path again, which could reach a later mount there.

`src/time.rs` is taken from fuser 0.19.0: the 0.18.0 conversion added the nanoseconds of a time before 1970 in the wrong direction and could panic, which ended the session. `parking_lot` is raised to 0.13 to share the parent project's version.

The source stays at 0.18.0. Release 0.19.0 waits for the session when a `BackgroundSession` is dropped and unmounts lazily as root, both of which conflict with the retryable ordinary unmount above.

The parent project's native FUSE tests exercise ordinary busy-unmount retry and recovery, backing-description `flock`, supported ioctls, and metadata cache invalidation. These checks do not claim to run the upstream XFS or PJDFS suites. The retained upstream source, license, examples, and tests remain attributable to the fuser authors.
