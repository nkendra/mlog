//! The few operating-system-specific pieces, kept here so the rest of the engine is portable
//! (`docs/architecture.md`, section 11).

use std::fs::{File, Metadata};
use std::io;

/// Reads up to `buf.len()` bytes at `offset` without moving a shared file cursor, so several
/// threads can read the same `File` at once. Returns fewer bytes only at end of file.
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match read_at_once(file, &mut buf[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

#[cfg(unix)]
fn read_at_once(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(windows)]
fn read_at_once(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    // Moves the handle's cursor, which is harmless because mlog never uses cursor-based reads
    // on a shared handle.
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

/// Writes all of `buf` at `offset` without moving a shared file cursor.
pub fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match write_at_once(file, &buf[done..], offset + done as u64) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => done += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn write_at_once(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, buf, offset)
}

#[cfg(windows)]
fn write_at_once(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, buf, offset)
}

/// Identifies a file independently of its path, to tell a file that grew from one that was
/// replaced (log rotation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
pub fn file_id(metadata: &Metadata) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    Some(FileId {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

/// Free space available to this user on the volume holding `path`, or `None` where unknown.
#[cfg(unix)]
pub fn available_space(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is a valid NUL-terminated string and `stat` is a valid out-pointer.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: statvfs succeeded, so it filled `stat`.
    let stat = unsafe { stat.assume_init() };
    #[allow(clippy::unnecessary_cast)] // field types differ between platforms
    Some(stat.f_bavail as u64 * stat.f_frsize as u64)
}

/// Needs `GetDiskFreeSpaceExW`. Until Windows is a target, the free space is unknown there.
#[cfg(not(unix))]
pub fn available_space(_path: &std::path::Path) -> Option<u64> {
    None
}

/// Windows needs the volume serial number and file index from `GetFileInformationByHandle`,
/// which `std` doesn't expose on stable. Until Windows is a target, replacement is detected
/// only by size and modification time.
#[cfg(not(unix))]
pub fn file_id(_metadata: &Metadata) -> Option<FileId> {
    None
}
