//! The Windows half of the extractor. Every file and directory is opened by
//! `NtCreateFile` relative to its parent's handle, with
//! `FILE_OPEN_REPARSE_POINT`, so no path is resolved from the destination's
//! name and no reparse point is followed. A finished file is renamed into
//! place through its own handle, relative to its parent's, and deleted
//! through it when anything fails.

use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Read};
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
    FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
    FileRenameInformationEx, NtCreateFile, NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_DIRECTORY, HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE,
    RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_WRITE,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_TRAVERSE, FileAttributeTagInfo, FileDispositionInfo,
    GetFileInformationByHandleEx, SYNCHRONIZE, SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::{At, Blocked, Dir, Unpacker};
use crate::{Entry, Error, Outcome};

/// What `IO_STATUS_BLOCK.Information` says when the file was made.
const FILE_CREATED: usize = 2;
const STATUS_NOT_A_DIRECTORY: NTSTATUS = 0xC000_0103_u32 as NTSTATUS;
const STATUS_OBJECT_NAME_COLLISION: NTSTATUS = 0xC000_0035_u32 as NTSTATUS;
const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x1;
const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x2;

/// Why a component may not be written on Windows, or `None` when it may.
pub(super) fn refused(name: &[u8]) -> Option<&'static str> {
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let Ok(name) = std::str::from_utf8(name) else {
        return Some("its name is not UTF-8");
    };
    if name
        .chars()
        .any(|c| c < ' ' || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        || name.ends_with('.')
        || name.ends_with(' ')
    {
        return Some("its name cannot be written on Windows");
    }
    let stem = name.split('.').next().unwrap_or(name);
    if RESERVED
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
    {
        return Some("its name is a Windows device name");
    }
    None
}

pub(super) fn open_dir(path: &Path) -> io::Result<Dir> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let dir = OwnedHandle::from(file);
    if attributes(&dir)? & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::from_raw_os_error(ERROR_DIRECTORY as i32));
    }
    Ok(dir)
}

impl Unpacker {
    pub(super) fn enter(&self, at: At, name: &[u8], _mode: u32) -> Result<Dir, Blocked> {
        let opened = open_at(
            at,
            name,
            FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_OPEN_IF,
            FILE_DIRECTORY_FILE,
        );
        let dir = match opened {
            Ok((dir, _)) => dir,
            Err(STATUS_NOT_A_DIRECTORY) => {
                return Err(Blocked::Skip(if self.is_reparse_point(at, name) {
                    "a directory on its path is a symlink"
                } else {
                    "a directory on its path is not a directory"
                }));
            }
            Err(status) => return Err(Blocked::Io(nt_error(status))),
        };
        // A junction or a directory symlink opens as itself, a directory
        // with the reparse point attribute, and is never entered.
        match attributes(&dir) {
            Ok(attrs) if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
                Err(Blocked::Skip("a directory on its path is a symlink"))
            }
            Ok(_) => Ok(dir),
            Err(e) => Err(Blocked::Io(e)),
        }
    }

    pub(super) fn file(
        &mut self,
        at: At,
        name: &[u8],
        entry: &Entry,
        data: &mut dyn Read,
    ) -> Result<Outcome, Error> {
        let temporary = self.temporary_name();
        let (handle, _) = open_at(
            at,
            temporary.as_bytes(),
            FILE_GENERIC_WRITE | DELETE | SYNCHRONIZE,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
        )
        .map_err(|status| Error::Io(nt_error(status)))?;
        let mut file = File::from(handle);
        let renamed = self
            .copy(entry.size, data, &mut file)
            .and_then(|()| rename_at(&file, at, name).map_err(Error::Io));
        match renamed {
            Ok(()) => {
                self.summary.files += 1;
                self.summary.bytes += entry.size;
                Ok(Outcome::Written)
            }
            Err(e) => {
                delete(&file);
                match e {
                    Error::Io(e)
                        if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                            && self.is_directory(at, name) =>
                    {
                        Ok(self.skip(entry, "a directory is in its place"))
                    }
                    e => Err(e),
                }
            }
        }
    }

    fn is_reparse_point(&self, at: At, name: &[u8]) -> bool {
        self.attributes_of(at, name)
            .is_some_and(|attrs| attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }

    fn is_directory(&self, at: At, name: &[u8]) -> bool {
        self.attributes_of(at, name)
            .is_some_and(|attrs| attrs & FILE_ATTRIBUTE_DIRECTORY != 0)
    }

    fn attributes_of(&self, at: At, name: &[u8]) -> Option<u32> {
        let (handle, _) =
            open_at(at, name, FILE_READ_ATTRIBUTES | SYNCHRONIZE, FILE_OPEN, 0).ok()?;
        attributes(&handle).ok()
    }
}

/// `NtCreateFile` of `name` relative to `at`, never through a reparse
/// point. Returns the handle and whether it was made.
fn open_at(
    at: At,
    name: &[u8],
    access: u32,
    disposition: u32,
    options: u32,
) -> Result<(OwnedHandle, bool), NTSTATUS> {
    // `refused` has checked the name is UTF-8 by the time it gets here.
    let wide: Vec<u16> = std::ffi::OsStr::new(std::str::from_utf8(name).unwrap_or("\u{fffd}"))
        .encode_wide()
        .collect();
    let bytes = (wide.len() * 2) as u16;
    let object_name = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: wide.as_ptr().cast_mut(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: at as HANDLE,
        ObjectName: &object_name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut handle: HANDLE = ptr::null_mut();
    // SAFETY: an all-zero IO_STATUS_BLOCK is valid for NtCreateFile to fill.
    let mut status_block: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is valid for the call, and the name's buffer
    // outlives it.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access,
            &attributes,
            &mut status_block,
            ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            disposition,
            options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        return Err(status);
    }
    // SAFETY: NtCreateFile succeeded and returned a handle nothing else owns.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle as _) };
    Ok((handle, status_block.Information == FILE_CREATED))
}

/// Renames the open file `file` to `name` in the directory `at`, replacing
/// a file there. `NtSetInformationFile` and not `SetFileInformationByHandle`,
/// which makes the name a full path and so cannot take it relative to `at`.
fn rename_at(file: &File, at: At, name: &[u8]) -> io::Result<()> {
    let wide: Vec<u16> = std::ffi::OsStr::new(std::str::from_utf8(name).unwrap_or("\u{fffd}"))
        .encode_wide()
        .collect();
    let name_at = offset_of!(FILE_RENAME_INFORMATION, FileName);
    let size = (name_at + wide.len() * 2).max(size_of::<FILE_RENAME_INFORMATION>());
    // u64 words keep the buffer aligned for the struct.
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    // SAFETY: the buffer is large enough and aligned for the struct and the
    // name that follows it.
    unsafe {
        (*info).Anonymous.Flags =
            FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS;
        (*info).RootDirectory = at as HANDLE;
        (*info).FileNameLength = (wide.len() * 2) as u32;
        ptr::copy_nonoverlapping(
            wide.as_ptr(),
            buffer.as_mut_ptr().cast::<u8>().add(name_at).cast::<u16>(),
            wide.len(),
        );
    }
    // SAFETY: an all-zero IO_STATUS_BLOCK is valid for the call to fill.
    let mut status_block: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: a valid handle and a buffer of the size given.
    let status = unsafe {
        NtSetInformationFile(
            file.as_raw_handle() as HANDLE,
            &mut status_block,
            buffer.as_ptr().cast::<c_void>(),
            size as u32,
            FileRenameInformationEx,
        )
    };
    if status < 0 {
        return Err(nt_error(status));
    }
    Ok(())
}

/// Marks an open file for deletion when its handle closes. A failure leaves
/// a temporary file behind, which is all it can do.
fn delete(file: &File) {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: a valid handle and a struct of the size given.
    unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileDispositionInfo,
            (&info as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        );
    }
}

fn attributes(handle: &OwnedHandle) -> io::Result<u32> {
    // SAFETY: an all-zero FILE_ATTRIBUTE_TAG_INFO is a valid buffer.
    let mut info: FILE_ATTRIBUTE_TAG_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: a valid handle and a buffer of the size given.
    let done = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle() as HANDLE,
            FileAttributeTagInfo,
            (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.FileAttributes)
}

fn nt_error(status: NTSTATUS) -> io::Error {
    if status == STATUS_OBJECT_NAME_COLLISION {
        return io::Error::from(io::ErrorKind::AlreadyExists);
    }
    // SAFETY: a pure function of its argument.
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
}
