//! A sparse file, packed into the bytes it holds.
//!
//! The writable-disk template is a 64 GiB ext4 filesystem in which a few
//! megabytes are not zero. A tarball of it would hold 64 GiB of zeros, or
//! rely on the sparse extensions of whichever `tar` unpacks it, and hashing
//! it would read all 64 GiB. So a release carries it packed, and the copy
//! to `~/.enclo/dist` unpacks it into a sparse file again.
//!
//! The format, all integers little-endian:
//!
//! ```text
//! magic     8 bytes  "ENCLOSPR"
//! version   u32      1
//! reserved  u32      0
//! size      u64      the length of the file
//! count     u64      how many extents follow
//! extents   count x (offset u64, length u64), sorted, not overlapping
//! data      the bytes of each extent, in order
//! ```
//!
//! Everything outside the extents is zero. [`pack`] leaves out every
//! 4 KiB block that is zero, whether the file stored it or not, so a
//! template made on any filesystem packs to the same bytes.
//!
//! On Windows the file [`unpack`] makes is marked sparse before it is sized,
//! since NTFS gives every byte of a plain file's length a cluster, and
//! [`pack`] reads the whole file, as it does on a filesystem that reports no
//! holes.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::Path;

use anyhow::{Context, Result, bail};

const MAGIC: &[u8; 8] = b"ENCLOSPR";
const VERSION: u32 = 1;
const HEADER: usize = 8 + 4 + 4 + 8 + 8;
const BLOCK: u64 = 4096;
/// More extents than any template has. A file that claims more is refused
/// before anything is allocated for them.
const MAX_EXTENTS: u64 = 1 << 20;

/// Packs the file at `src` into a new file at `dst`.
pub fn pack(src: &Path, dst: &Path) -> Result<()> {
    let mut input = File::open(src).with_context(|| format!("opening {}", src.display()))?;
    let size = input.metadata()?.len();
    let extents =
        nonzero_extents(&mut input, size).with_context(|| format!("reading {}", src.display()))?;

    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .with_context(|| format!("creating {}", dst.display()))?;
    let mut out = BufWriter::new(output);
    out.write_all(MAGIC)?;
    out.write_all(&VERSION.to_le_bytes())?;
    out.write_all(&0u32.to_le_bytes())?;
    out.write_all(&size.to_le_bytes())?;
    out.write_all(&(extents.len() as u64).to_le_bytes())?;
    for (offset, length) in &extents {
        out.write_all(&offset.to_le_bytes())?;
        out.write_all(&length.to_le_bytes())?;
    }
    let mut buffer = vec![0u8; 1 << 20];
    for (offset, length) in &extents {
        input.seek(SeekFrom::Start(*offset))?;
        let mut left = *length;
        while left > 0 {
            let n = left.min(buffer.len() as u64) as usize;
            input.read_exact(&mut buffer[..n])?;
            out.write_all(&buffer[..n])?;
            left -= n as u64;
        }
    }
    out.into_inner()
        .map_err(|e| e.into_error())?
        .sync_all()
        .with_context(|| format!("writing {}", dst.display()))?;
    Ok(())
}

/// The runs of 4 KiB blocks of `file` that hold a byte other than zero.
/// Holes the filesystem reports are skipped without being read.
fn nonzero_extents(file: &mut File, size: u64) -> Result<Vec<(u64, u64)>> {
    let mut extents: Vec<(u64, u64)> = Vec::new();
    let mut block = vec![0u8; BLOCK as usize];
    let mut position = 0u64;
    while position < size {
        let (data_start, data_end) = match data_region(file, position, size) {
            Some(region) => region,
            None => break,
        };
        // Whole blocks, so an extent never splits one.
        let mut at = data_start / BLOCK * BLOCK;
        while at < data_end {
            let length = BLOCK.min(size - at) as usize;
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(&mut block[..length])?;
            if block[..length].iter().any(|&b| b != 0) {
                match extents.last_mut() {
                    Some((offset, len)) if *offset + *len == at => *len += length as u64,
                    _ => extents.push((at, length as u64)),
                }
            }
            at += length as u64;
        }
        position = data_end.max(at);
    }
    Ok(extents)
}

/// The next region of `file` at or after `from` that the filesystem says
/// may hold data, as a start and an end. None when only a hole is left.
/// A filesystem that cannot say is read whole.
#[cfg(windows)]
fn data_region(_: &File, from: u64, size: u64) -> Option<(u64, u64)> {
    Some((from, size))
}

#[cfg(unix)]
fn data_region(file: &File, from: u64, size: u64) -> Option<(u64, u64)> {
    let fd = file.as_raw_fd();
    // SAFETY: lseek on a descriptor this function borrows. It moves the
    // file position, which every read here sets again first.
    let start = unsafe { libc::lseek(fd, from as libc::off_t, libc::SEEK_DATA) };
    if start < 0 {
        return match std::io::Error::last_os_error().raw_os_error() {
            // No data after `from`.
            Some(libc::ENXIO) => None,
            // The filesystem does not report holes.
            _ => Some((from, size)),
        };
    }
    // SAFETY: as above.
    let end = unsafe { libc::lseek(fd, start, libc::SEEK_HOLE) };
    let end = if end < 0 { size } else { end as u64 };
    Some((start as u64, end.min(size)))
}

/// Unpacks `packed` into a new sparse file at `dst`.
pub fn unpack(packed: &[u8], dst: &Path) -> Result<()> {
    let (size, extents, data) = parse(packed)?;
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .with_context(|| format!("creating {}", dst.display()))?;
    #[cfg(windows)]
    set_sparse(&out).with_context(|| format!("making {} sparse", dst.display()))?;
    out.set_len(size)
        .with_context(|| format!("sizing {}", dst.display()))?;
    let mut at = 0usize;
    for (offset, length) in extents {
        let length = length as usize;
        out.seek(SeekFrom::Start(offset))?;
        out.write_all(&data[at..at + length])
            .with_context(|| format!("writing {}", dst.display()))?;
        at += length;
    }
    out.sync_all()
        .with_context(|| format!("writing {}", dst.display()))?;
    Ok(())
}

/// Marks a file sparse, so the length it is given takes no clusters.
#[cfg(windows)]
pub fn set_sparse(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut returned = 0u32;
    // SAFETY: a valid handle, no input and no output buffer.
    let done = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if done == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Where each run of data goes, as an offset and a length.
type Extents = Vec<(u64, u64)>;

/// The size, the extents and the data of a packed file, all checked.
fn parse(packed: &[u8]) -> Result<(u64, Extents, &[u8])> {
    let u64_at = |at: usize| u64::from_le_bytes(packed[at..at + 8].try_into().unwrap());
    if packed.len() < HEADER || &packed[..8] != MAGIC {
        bail!("not a packed sparse file");
    }
    let version = u32::from_le_bytes(packed[8..12].try_into().unwrap());
    if version != VERSION {
        bail!("a packed sparse file of version {version}, and this enclo reads {VERSION}");
    }
    let size = u64_at(16);
    let count = u64_at(24);
    if count > MAX_EXTENTS {
        bail!("a packed sparse file that claims {count} extents");
    }
    let table_end = HEADER + count as usize * 16;
    if packed.len() < table_end {
        bail!("a packed sparse file cut short in its table");
    }
    let mut extents = Vec::with_capacity(count as usize);
    let mut previous_end = 0u64;
    let mut total = 0u64;
    for index in 0..count as usize {
        let offset = u64_at(HEADER + index * 16);
        let length = u64_at(HEADER + index * 16 + 8);
        let end = offset
            .checked_add(length)
            .filter(|end| *end <= size && offset >= previous_end && length > 0)
            .with_context(|| {
                format!("extent {index} of a packed sparse file is out of order or out of range")
            })?;
        previous_end = end;
        total += length;
        extents.push((offset, length));
    }
    let data = &packed[table_end..];
    if data.len() as u64 != total {
        bail!(
            "a packed sparse file holds {} bytes of data, and its table says {total}",
            data.len()
        );
    }
    Ok((size, extents, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("enclo-sparse-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_sparse_file_packs_small_and_unpacks_to_the_same_bytes() {
        let dir = temp("roundtrip");
        let src = dir.join("disk");
        let size = 3 << 30;
        let mut file = File::create(&src).unwrap();
        file.set_len(size).unwrap();
        // Data at the start, in the middle across a block edge, written
        // zeros, and a last block that is not whole.
        let writes: &[(u64, &[u8])] = &[
            (0, b"superblock"),
            (BLOCK * 1000 - 3, b"across"),
            (BLOCK * 2000, &[0u8; 8192]),
            (size - 5, b"tail!"),
        ];
        for (at, bytes) in writes {
            file.seek(SeekFrom::Start(*at)).unwrap();
            file.write_all(bytes).unwrap();
        }
        drop(file);

        let packed = dir.join("disk.sparse");
        pack(&src, &packed).unwrap();
        let bytes = std::fs::read(&packed).unwrap();
        // Four blocks hold data. The written zeros are left out.
        assert_eq!(bytes.len(), HEADER + 3 * 16 + 4 * BLOCK as usize);
        let (unpacked_size, extents, _) = parse(&bytes).unwrap();
        assert_eq!(unpacked_size, size);
        assert_eq!(
            extents,
            [(0, BLOCK), (BLOCK * 999, 2 * BLOCK), (size - BLOCK, BLOCK)]
        );

        let out = dir.join("disk.out");
        unpack(&bytes, &out).unwrap();
        assert_eq!(std::fs::metadata(&out).unwrap().len(), size);
        let mut file = File::open(&out).unwrap();
        for (at, expected) in writes {
            let mut buffer = vec![0u8; expected.len()];
            file.seek(SeekFrom::Start(*at)).unwrap();
            file.read_exact(&mut buffer).unwrap();
            assert_eq!(&buffer, expected);
        }
        // Sparse: far less on disk than its length. APFS gave these four
        // blocks 4 MiB, so the bound is loose.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert!(std::fs::metadata(&out).unwrap().blocks() * 512 < 64 << 20);
        }
        #[cfg(windows)]
        assert!(allocated(&out) < 64 << 20);
        // A second unpack does not overwrite.
        assert!(unpack(&bytes, &out).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_packed_file_is_refused() {
        let dir = temp("damaged");
        let src = dir.join("disk");
        std::fs::write(&src, b"data").unwrap();
        let packed = dir.join("disk.sparse");
        pack(&src, &packed).unwrap();
        let good = std::fs::read(&packed).unwrap();
        assert!(parse(&good).is_ok());

        assert!(parse(b"short").is_err());
        let mut wrong_magic = good.clone();
        wrong_magic[0] = b'X';
        assert!(parse(&wrong_magic).is_err());
        let mut cut = good.clone();
        cut.pop();
        assert!(parse(&cut).is_err());
        let mut past_end = good.clone();
        // The one extent's offset, moved past the file's size.
        past_end[HEADER..HEADER + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(parse(&past_end).is_err());
        let mut many = good.clone();
        many[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(parse(&many).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The bytes a file takes on disk.
    #[cfg(windows)]
    fn allocated(path: &Path) -> u64 {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut high = 0u32;
        // SAFETY: a NUL-terminated path and a place for the high word.
        let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
        (u64::from(high) << 32) | u64::from(low)
    }
}
