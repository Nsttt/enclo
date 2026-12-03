//! File modes, which Windows does not have.
//!
//! On Unix these are std's own traits. On Windows `mode` is accepted and
//! does nothing: everything enclo makes is under the user's profile, whose
//! ACL already keeps other users out, and each new file and directory
//! inherits that ACL. So `use enclo_sys::fs::{DirBuilderExt,
//! OpenOptionsExt}` keeps one call site for both.

#[cfg(unix)]
pub use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

/// `mode` for [`std::fs::OpenOptions`], which does nothing on Windows.
#[cfg(windows)]
pub trait OpenOptionsExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
}

#[cfg(windows)]
impl OpenOptionsExt for std::fs::OpenOptions {
    fn mode(&mut self, _: u32) -> &mut Self {
        self
    }
}

/// `mode` for [`std::fs::DirBuilder`], which does nothing on Windows.
#[cfg(windows)]
pub trait DirBuilderExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
}

#[cfg(windows)]
impl DirBuilderExt for std::fs::DirBuilder {
    fn mode(&mut self, _: u32) -> &mut Self {
        self
    }
}

/// Sets a path's permission bits on Unix, and does nothing on Windows.
pub fn set_mode(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// An open file as the system names it: a descriptor on Unix, a handle on
/// Windows.
#[cfg(unix)]
pub type RawFile = std::os::fd::RawFd;
/// An open file as the system names it: a descriptor on Unix, a handle on
/// Windows.
#[cfg(windows)]
pub type RawFile = std::os::windows::io::RawHandle;

/// The name of an open file, for [`borrow`].
pub fn raw(file: &std::fs::File) -> RawFile {
    #[cfg(unix)]
    {
        std::os::fd::AsRawFd::as_raw_fd(file)
    }
    #[cfg(windows)]
    {
        std::os::windows::io::AsRawHandle::as_raw_handle(file)
    }
}

/// This process's stderr.
pub fn stderr_raw() -> RawFile {
    #[cfg(unix)]
    {
        libc::STDERR_FILENO
    }
    #[cfg(windows)]
    {
        std::os::windows::io::AsRawHandle::as_raw_handle(&std::io::stderr())
    }
}

/// The file `raw` names, as a `File` that does not close it.
///
/// # Safety
///
/// `raw` must name an open file for as long as the result is used.
pub unsafe fn borrow(raw: RawFile) -> std::mem::ManuallyDrop<std::fs::File> {
    #[cfg(unix)]
    {
        // SAFETY: the caller keeps the descriptor open, and ManuallyDrop
        // keeps the File from closing it.
        std::mem::ManuallyDrop::new(unsafe { std::os::fd::FromRawFd::from_raw_fd(raw) })
    }
    #[cfg(windows)]
    {
        // SAFETY: as above, for the handle.
        std::mem::ManuallyDrop::new(unsafe {
            std::os::windows::io::FromRawHandle::from_raw_handle(raw)
        })
    }
}

/// Whether an open file has no name left: its last link was removed, or on
/// Windows it is waiting to be deleted.
pub fn removed(file: &std::fs::File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        file.metadata().is_ok_and(|meta| meta.nlink() == 0)
    }
    #[cfg(windows)]
    {
        windows::standard_info(file).is_ok_and(|info| info.DeletePending || info.NumberOfLinks == 0)
    }
}

/// Whether two open files are the same file.
pub fn same_file(a: &std::fs::File, b: &std::fs::File) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (a, b) = (a.metadata()?, b.metadata()?);
        Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
    }
    #[cfg(windows)]
    {
        Ok(windows::identity(a)? == windows::identity(b)?)
    }
}

/// The bytes free to this user on the volume that holds `path`.
pub fn free_space(path: &std::path::Path) -> std::io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path =
            std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
        // SAFETY: `statvfs` is a plain C struct that the call fills in, and
        // all-zero bytes are a valid value of it.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: the path is a valid C string and the struct is ours.
        if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(stat.f_bavail as u64 * stat.f_frsize as u64)
    }
    #[cfg(windows)]
    {
        windows::free_space(path)
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_STANDARD_INFO, FileStandardInfo, GetDiskFreeSpaceExW,
        GetFileInformationByHandle, GetFileInformationByHandleEx,
    };

    pub(super) fn standard_info(file: &std::fs::File) -> io::Result<FILE_STANDARD_INFO> {
        // SAFETY: an all-zero FILE_STANDARD_INFO is a valid buffer.
        let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: a valid handle and a buffer of the size given.
        let done = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileStandardInfo,
                (&mut info as *mut FILE_STANDARD_INFO).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    /// The volume and the file index, which together name a file.
    pub(super) fn identity(file: &std::fs::File) -> io::Result<(u32, u32, u32)> {
        // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is a valid buffer.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid handle and a buffer for the call to fill.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    }

    pub(super) fn free_space(path: &std::path::Path) -> io::Result<u64> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut free = 0u64;
        // SAFETY: a NUL-terminated path and a place for the one figure
        // asked for.
        let done = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(free)
    }
}

/// A path's permission bits on Unix, and `None` on Windows, which has
/// none. For checks that hold where there are modes to check.
pub fn mode_of(path: &std::path::Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode() & 0o7777)
    }
    #[cfg(windows)]
    {
        let _ = path;
        None
    }
}

/// Locks one byte of a file for this handle alone, without waiting. Returns
/// whether it was taken. Windows only, where a lock cannot be handed to a
/// child process the way Unix hands it a descriptor: a sandbox's supervisor
/// and its VM process each lock a byte of their own, and a lock of the
/// whole file, which is what `File::try_lock` takes, conflicts with either.
#[cfg(windows)]
pub fn try_lock_byte(file: &std::fs::File, offset: u32) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;
    // SAFETY: an all-zero OVERLAPPED is valid, and its offset names the
    // byte.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.Anonymous.Anonymous.Offset = offset;
    // SAFETY: a valid handle and an OVERLAPPED that outlives the call, which
    // does not wait.
    let done = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if done != 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        return Ok(false);
    }
    Err(err)
}

/// Unlocks a byte [`try_lock_byte`] locked.
#[cfg(windows)]
pub fn unlock_byte(file: &std::fs::File, offset: u32) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::UnlockFile;
    // SAFETY: a valid handle.
    if unsafe { UnlockFile(file.as_raw_handle(), offset, 0, 1, 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Locks one byte as [`try_lock_byte`] does, trying again until `patience`
/// has passed: whoever started this process may hold the whole file for a
/// moment longer, and `enclo ls` takes it for an instant to look.
#[cfg(windows)]
pub fn lock_byte_within(
    file: &std::fs::File,
    offset: u32,
    patience: std::time::Duration,
) -> std::io::Result<bool> {
    let deadline = std::time::Instant::now() + patience;
    loop {
        if try_lock_byte(file, offset)? {
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_byte_lock_conflicts_with_a_whole_file_lock_and_not_with_another_byte() {
        let path = std::env::temp_dir().join(format!("enclo-sys-lock-{}", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        let open = || {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap()
        };
        let (supervisor, vm, other) = (open(), open(), open());
        assert!(try_lock_byte(&supervisor, 0).unwrap());
        assert!(try_lock_byte(&vm, 1).unwrap());
        assert!(!try_lock_byte(&other, 0).unwrap());
        assert!(other.try_lock().is_err());
        drop(supervisor);
        // The VM's byte alone still keeps the whole file from being taken.
        assert!(other.try_lock().is_err());
        assert!(try_lock_byte(&other, 0).unwrap());
        unlock_byte(&other, 0).unwrap();
        drop(vm);
        other.try_lock().unwrap();
        drop(other);
        std::fs::remove_file(&path).unwrap();
    }
}

/// Copies a sparse file into a new file at `to`, keeping its holes: only
/// the ranges the filesystem says hold data are read and written. On
/// Windows the copy is marked sparse first, since NTFS gives a plain file a
/// cluster for every byte of its length.
#[cfg(windows)]
pub fn copy_sparse(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES, FSCTL_SET_SPARSE,
    };

    let mut input = std::fs::File::open(from)?;
    let size = input.metadata()?.len();
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let copied = (|| {
        let mut returned = 0u32;
        // SAFETY: a valid handle, no buffers.
        if unsafe {
            DeviceIoControl(
                output.as_raw_handle(),
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        output.set_len(size)?;
        let mut buffer = vec![0u8; 1 << 20];
        let mut from_offset = 0i64;
        loop {
            let query = FILE_ALLOCATED_RANGE_BUFFER {
                FileOffset: from_offset,
                Length: size as i64 - from_offset,
            };
            let mut ranges = vec![
                FILE_ALLOCATED_RANGE_BUFFER {
                    FileOffset: 0,
                    Length: 0
                };
                256
            ];
            let mut got = 0u32;
            // SAFETY: an input struct and an output array of the sizes given.
            let done = unsafe {
                DeviceIoControl(
                    input.as_raw_handle(),
                    FSCTL_QUERY_ALLOCATED_RANGES,
                    (&query as *const FILE_ALLOCATED_RANGE_BUFFER).cast(),
                    size_of::<FILE_ALLOCATED_RANGE_BUFFER>() as u32,
                    ranges.as_mut_ptr().cast(),
                    (ranges.len() * size_of::<FILE_ALLOCATED_RANGE_BUFFER>()) as u32,
                    &mut got,
                    std::ptr::null_mut(),
                )
            };
            let more = done == 0
                && std::io::Error::last_os_error().raw_os_error() == Some(ERROR_MORE_DATA as i32);
            if done == 0 && !more {
                return Err(std::io::Error::last_os_error());
            }
            let count = got as usize / size_of::<FILE_ALLOCATED_RANGE_BUFFER>();
            for range in &ranges[..count] {
                input.seek(SeekFrom::Start(range.FileOffset as u64))?;
                output.seek(SeekFrom::Start(range.FileOffset as u64))?;
                let mut left = range.Length as u64;
                while left > 0 {
                    let n = left.min(buffer.len() as u64) as usize;
                    input.read_exact(&mut buffer[..n])?;
                    // A run of zeros inside an allocated range stays a hole.
                    if buffer[..n].iter().all(|&b| b == 0) {
                        output.seek(SeekFrom::Current(n as i64))?;
                    } else {
                        output.write_all(&buffer[..n])?;
                    }
                    left -= n as u64;
                }
                from_offset = range.FileOffset + range.Length;
            }
            if !more || count == 0 {
                break;
            }
        }
        output.sync_all()
    })();
    if copied.is_err() {
        drop(output);
        let _ = std::fs::remove_file(to);
    }
    copied
}

/// Opening without following a symlink at the last component: `O_NOFOLLOW`
/// on Unix, and on Windows `FILE_FLAG_OPEN_REPARSE_POINT`, which opens a
/// reparse point as itself.
pub trait NoFollow {
    fn no_follow(&mut self) -> &mut Self;
}

impl NoFollow for std::fs::OpenOptions {
    fn no_follow(&mut self) -> &mut Self {
        #[cfg(unix)]
        {
            std::os::unix::fs::OpenOptionsExt::custom_flags(self, libc::O_NOFOLLOW)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::OpenOptionsExt::custom_flags(self, 0x0020_0000)
        }
    }
}

/// The bytes a file takes on disk, which for a sparse file is less than its
/// length.
pub fn allocated(path: &std::path::Path, meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        let _ = path;
        std::os::unix::fs::MetadataExt::blocks(meta) * 512
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;
        if !meta.is_file() {
            return 0;
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut high = 0u32;
        // SAFETY: a NUL-terminated path and a place for the high word.
        let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
        if low == u32::MAX && std::io::Error::last_os_error().raw_os_error() != Some(0) {
            return meta.len();
        }
        (u64::from(high) << 32) | u64::from(low)
    }
}
