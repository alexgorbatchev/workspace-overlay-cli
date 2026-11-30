//! Native operations on one backing open description.
use crate::{file::OpenFile, view::errno};
use std::{io, os::fd::AsRawFd};

impl OpenFile {
    fn native_operation<T>(
        &self,
        operation: impl FnOnce(&std::fs::File) -> io::Result<T>,
    ) -> io::Result<T> {
        if self.direct_io() {
            return Err(errno(libc::ENOTSUP));
        }
        self.native(operation)
    }
    pub(crate) fn seek(&self, offset: i64, whence: i32) -> io::Result<i64> {
        if self.direct_io() {
            // Merged content is held in memory and has no holes.
            let size = self.metadata()?.size as i64;
            return match whence {
                _ if offset < 0 || offset >= size => Err(errno(libc::ENXIO)),
                libc::SEEK_DATA => Ok(offset),
                libc::SEEK_HOLE => Ok(size),
                _ => Err(errno(libc::EINVAL)),
            };
        }
        self.native_operation(|file| {
            // SAFETY: the read guard in native_operation retains this descriptor.
            let result = unsafe { libc::lseek(file.as_raw_fd(), offset, whence) };
            if result < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(result)
            }
        })
    }
    pub(crate) fn allocate(&self, offset: u64, length: u64, mode: i32) -> io::Result<()> {
        self.native_operation(|file| {
            let offset = i64::try_from(offset).map_err(|_| errno(libc::EINVAL))?;
            let length = i64::try_from(length).map_err(|_| errno(libc::EINVAL))?;
            // SAFETY: the descriptor is borrowed for this syscall; offsets are checked.
            if unsafe { libc::fallocate(file.as_raw_fd(), mode, offset, length) } < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
    }
    /// Apply a whole-file lock to the open description without waiting; the
    /// FUSE owner schedules blocking requests separately. A merged file locks
    /// its final contribution, and an explanation stands for no file to lock.
    pub(crate) fn lock(&self, typ: i32) -> io::Result<()> {
        let operation = match typ {
            libc::F_RDLCK => libc::LOCK_SH,
            libc::F_WRLCK => libc::LOCK_EX,
            libc::F_UNLCK => libc::LOCK_UN,
            _ => return Err(errno(libc::EINVAL)),
        };
        if self.is_notice() {
            return Ok(());
        }
        self.native(|file| {
            // SAFETY: this syscall borrows the retained descriptor.
            if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
    }
    pub(crate) fn ioctl(
        &self,
        command: u32,
        _argument: u64,
        input: &[u8],
        output_size: u32,
    ) -> io::Result<(i32, Vec<u8>)> {
        self.native_operation(|file| {
            // Linux's restricted FUSE ioctl protocol copies _IOC buffers, never
            // the caller's virtual address into the server's address space.
            // Unknown ioctls may contain nested pointers or lengths extending
            // beyond _IOC_SIZE (for example FIEMAP); they are not safe to forward.
            if ![
                libc::FS_IOC_GETFLAGS,
                libc::FS_IOC_SETFLAGS,
                libc::FS_IOC_GETVERSION,
                libc::FS_IOC_SETVERSION,
                libc::FS_IOC32_GETFLAGS,
                libc::FS_IOC32_SETFLAGS,
                libc::FS_IOC32_GETVERSION,
                libc::FS_IOC32_SETVERSION,
            ]
            .contains(&(command as libc::Ioctl))
            {
                return Err(errno(libc::ENOTTY));
            }
            let direction = command >> 30;
            let size = ((command >> 16) & 0x3fff) as usize;
            if direction == 0 || size == 0 {
                return Err(errno(libc::ENOTTY));
            }
            let writes = direction & 1 != 0;
            let reads = direction & 2 != 0;
            // fuse_fileattr_get/set uses a native u32 even though GETFLAGS
            // encodes sizeof(long). Ordinary requests retain their encoded size.
            let transferred = if reads {
                output_size as usize
            } else {
                input.len()
            };
            if transferred != 4 && transferred != size {
                return Err(errno(libc::EINVAL));
            }
            let mut buffer = vec![0u8; size];
            if writes {
                buffer[..input.len()].copy_from_slice(input);
            }
            // SAFETY: restricted FUSE supplies an encoded, bounded byte buffer.
            // The kernel copies user memory; it does not dereference it as Rust data.
            let result = unsafe {
                libc::ioctl(
                    file.as_raw_fd(),
                    command as libc::Ioctl,
                    buffer.as_mut_ptr(),
                )
            };
            if result < 0 {
                return Err(io::Error::last_os_error());
            }
            if reads {
                buffer.truncate(transferred);
            } else {
                buffer.clear();
            }
            Ok((result, buffer))
        })
    }
}
