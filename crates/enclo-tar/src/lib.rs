//! The tar streams enclo moves files with, between the host and a sandbox.
//!
//! - [`Writer`] writes ustar, with a pax record for a path or a link target
//!   over 100 bytes and for a size of 8 GiB or more.
//! - [`Reader`] reads that, GNU long names and base-256 sizes as well, and
//!   checks every header's checksum.
//! - [`pack`] walks a directory into a [`Writer`] without following a
//!   symlink.
//! - [`Unpacker`] writes the members of an archive under one directory. It
//!   trusts nothing in the archive: see `unpack.rs` for the rules.
//!
//! Nothing here holds a file in memory. File data goes from one descriptor
//! to the other in blocks of 64 KiB, and the only buffers that grow with the
//! archive are a pax record, at most 64 KiB, and a GNU long name, at most
//! 4 KiB.
//!
//! What is left out: sparse files, extended attributes, ACLs, owners by
//! name, and every header type other than files, directories, symlinks and
//! hard links, which [`Reader`] hands on as [`Kind::Other`].

use std::fmt;
use std::io::{self, Read, Write};

mod pack;
mod unpack;

pub use pack::{PackSummary, pack, pack_under};
pub use unpack::{Dir, MAX_LISTED, Outcome, Policy, Summary, Unpacker, open_dir};

/// The unit of a tar archive.
pub const BLOCK: usize = 512;
/// The largest pax record block and GNU long name a [`Reader`] takes.
pub const MAX_PAX_BYTES: u64 = 64 * 1024;
/// The longest path a member may have.
pub const MAX_PATH: usize = 4096;

/// How much of a file is moved at a time.
const CHUNK: usize = 64 * 1024;
/// The largest size an 11-digit octal field holds, 8 GiB less one byte.
const MAX_OCTAL_SIZE: u64 = 0o777_7777_7777;

/// Why an archive could not be written or read.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// A member that would land outside the destination, or that is not a
    /// path at all. The extraction stops.
    Unsafe(String),
    /// A stream that is not a tar archive, or is cut short.
    Format(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Unsafe(why) => write!(f, "an unsafe archive member: {why}"),
            Error::Format(why) => write!(f, "not a valid tar stream: {why}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

/// What a member is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Hardlink,
    /// Any other type flag: a device, a FIFO, or something this crate does
    /// not know.
    Other(u8),
}

/// One member's header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    /// As the archive has it, with no trailing `/`. Not checked: see
    /// [`Unpacker`] for what a path may be.
    pub path: Vec<u8>,
    /// The target of a symlink or a hard link, and empty for the rest.
    pub link: Vec<u8>,
    pub mode: u32,
    pub mtime: u64,
    /// How many bytes of data follow the header.
    pub size: u64,
}

/// Writes a tar archive to `out`.
pub struct Writer<W: Write> {
    out: W,
}

impl<W: Write> Writer<W> {
    pub fn new(out: W) -> Writer<W> {
        Writer { out }
    }

    /// A directory. `path` names it without a trailing `/`, or is `.` for
    /// the root of the archive.
    pub fn dir(&mut self, path: &[u8], mode: u32, mtime: u64) -> io::Result<()> {
        let mut name = path.to_vec();
        name.push(b'/');
        self.header(b'5', &name, b"", mode, mtime, 0)
    }

    /// A file of `size` bytes, read from `data`. A reader that ends early is
    /// padded with zeros and one with more is cut, so the archive stays
    /// valid when the file changes while it is read. Returns how many bytes
    /// came from `data`.
    pub fn file(
        &mut self,
        path: &[u8],
        mode: u32,
        mtime: u64,
        size: u64,
        data: &mut dyn Read,
    ) -> io::Result<u64> {
        self.header(b'0', path, b"", mode, mtime, size)?;
        let mut buffer = vec![0u8; CHUNK];
        let mut left = size;
        let mut read = 0;
        let mut ended = false;
        while left > 0 {
            let want = left.min(CHUNK as u64) as usize;
            let got = if ended {
                0
            } else {
                match data.read(&mut buffer[..want]) {
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            };
            if got == 0 {
                // Shorter than its header said: the rest is zeros.
                ended = true;
                buffer[..want].fill(0);
                self.out.write_all(&buffer[..want])?;
                left -= want as u64;
                continue;
            }
            self.out.write_all(&buffer[..got])?;
            read += got as u64;
            left -= got as u64;
        }
        self.pad(size)?;
        Ok(read)
    }

    pub fn symlink(&mut self, path: &[u8], target: &[u8], mtime: u64) -> io::Result<()> {
        self.header(b'2', path, target, 0o777, mtime, 0)
    }

    /// Ends the archive with its two zero blocks and returns the writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.out.write_all(&[0u8; 2 * BLOCK])?;
        self.out.flush()?;
        Ok(self.out)
    }

    fn pad(&mut self, size: u64) -> io::Result<()> {
        let rest = (size % BLOCK as u64) as usize;
        if rest != 0 {
            self.out.write_all(&[0u8; BLOCK][..BLOCK - rest])?;
        }
        Ok(())
    }

    fn header(
        &mut self,
        flag: u8,
        path: &[u8],
        link: &[u8],
        mode: u32,
        mtime: u64,
        size: u64,
    ) -> io::Result<()> {
        if path.is_empty() || path.contains(&0) || link.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a tar member's path is empty or holds a NUL byte",
            ));
        }
        let mut records = Vec::new();
        if path.len() > 100 {
            records.extend(pax_record(b"path", path));
        }
        if link.len() > 100 {
            records.extend(pax_record(b"linkpath", link));
        }
        if size > MAX_OCTAL_SIZE {
            records.extend(pax_record(b"size", size.to_string().as_bytes()));
        }
        if !records.is_empty() {
            let block = ustar(
                b'x',
                b"././@PaxHeader",
                b"",
                0o644,
                mtime,
                records.len() as u64,
            );
            self.out.write_all(&block)?;
            self.out.write_all(&records)?;
            self.pad(records.len() as u64)?;
        }
        self.out
            .write_all(&ustar(flag, cut(path), cut(link), mode, mtime, size))
    }
}

/// The first 100 bytes, which is what a header has room for. The rest is in
/// a pax record.
fn cut(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.len().min(100)]
}

/// One pax record, `"<length> <key>=<value>\n"`, where the length counts
/// itself.
fn pax_record(key: &[u8], value: &[u8]) -> Vec<u8> {
    let rest = 1 + key.len() + 1 + value.len() + 1;
    let mut length = rest + 1;
    while length != rest + length.to_string().len() {
        length = rest + length.to_string().len();
    }
    let mut record = Vec::with_capacity(length);
    record.extend(length.to_string().as_bytes());
    record.push(b' ');
    record.extend(key);
    record.push(b'=');
    record.extend(value);
    record.push(b'\n');
    record
}

/// A ustar header block.
fn ustar(flag: u8, name: &[u8], link: &[u8], mode: u32, mtime: u64, size: u64) -> [u8; BLOCK] {
    let mut block = [0u8; BLOCK];
    block[..name.len()].copy_from_slice(name);
    octal(&mut block[100..108], u64::from(mode & 0o7777));
    octal(&mut block[108..116], 0);
    octal(&mut block[116..124], 0);
    if size > MAX_OCTAL_SIZE {
        // Base 256: the high bit of the first byte, then the number.
        let field = &mut block[124..136];
        field[0] = 0x80;
        let bytes = size.to_be_bytes();
        field[4..].copy_from_slice(&bytes);
    } else {
        octal(&mut block[124..136], size);
    }
    octal(&mut block[136..148], mtime.min(0o777_7777_7777));
    block[156] = flag;
    block[157..157 + link.len()].copy_from_slice(link);
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    block[148..156].fill(b' ');
    let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
    // Six digits, a NUL and a space, as tar writes it.
    let digits = format!("{sum:06o}");
    block[148..154].copy_from_slice(digits.as_bytes());
    block[154] = 0;
    block[155] = b' ';
    block
}

/// A number as zero-padded octal digits and a NUL.
fn octal(field: &mut [u8], value: u64) {
    let last = field.len() - 1;
    let digits = format!("{value:0last$o}");
    field[..last].copy_from_slice(digits.as_bytes());
    field[last] = 0;
}

/// Reads a tar archive from `input`.
pub struct Reader<R: Read> {
    input: R,
    /// Data of the current member not read yet.
    left: u64,
    /// Zeros after it, to the end of its last block.
    padding: u64,
    ended: bool,
}

/// What a pax record or a GNU long header says about the member after it.
#[derive(Default)]
struct Overrides {
    path: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    size: Option<u64>,
}

impl<R: Read> Reader<R> {
    pub fn new(input: R) -> Reader<R> {
        Reader {
            input,
            left: 0,
            padding: 0,
            ended: false,
        }
    }

    /// The next member, or `None` at the end of the archive. What was not
    /// read of the member before is skipped. Not an `Iterator`: a member's
    /// data is read through the reader between two calls.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Entry>, Error> {
        if self.ended {
            return Ok(None);
        }
        let mut over = Overrides::default();
        loop {
            self.skip_rest()?;
            let mut block = [0u8; BLOCK];
            if !self.read_block(&mut block)? || block.iter().all(|&b| b == 0) {
                // The end: one zero block, the second, or the end of the
                // stream where a header would start.
                self.ended = true;
                return Ok(None);
            }
            check_sum(&block)?;
            let flag = block[156];
            let size = match over.size {
                Some(size) if !matches!(flag, b'x' | b'g' | b'L' | b'K') => size,
                _ => number(&block[124..136])?,
            };
            match flag {
                b'x' | b'g' | b'L' | b'K' => {
                    let limit = if matches!(flag, b'L' | b'K') {
                        MAX_PATH as u64 + 1
                    } else {
                        MAX_PAX_BYTES
                    };
                    if size > limit {
                        return Err(Error::Format(format!(
                            "an extended header of {size} bytes, over the {limit} allowed"
                        )));
                    }
                    let mut data = vec![0u8; size as usize];
                    self.left = size;
                    self.padding = pad_of(size);
                    self.data().read_exact(&mut data).map_err(truncated)?;
                    match flag {
                        b'x' => parse_pax(&data, &mut over)?,
                        b'g' => {}
                        b'L' => over.path = Some(until_nul(&data).to_vec()),
                        _ => over.link = Some(until_nul(&data).to_vec()),
                    }
                    continue;
                }
                _ => {}
            }
            let kind = match flag {
                b'0' | 0 | b'7' => Kind::File,
                b'1' => Kind::Hardlink,
                b'2' => Kind::Symlink,
                b'5' => Kind::Dir,
                other => Kind::Other(other),
            };
            let mut path = match over.path.take() {
                Some(path) => path,
                None => {
                    let name = until_nul(&block[..100]);
                    let prefix = until_nul(&block[345..500]);
                    if &block[257..262] == b"ustar" && !prefix.is_empty() {
                        let mut joined = prefix.to_vec();
                        joined.push(b'/');
                        joined.extend(name);
                        joined
                    } else {
                        name.to_vec()
                    }
                }
            };
            while path.len() > 1 && path.ends_with(b"/") {
                path.pop();
            }
            let link = over
                .link
                .take()
                .unwrap_or_else(|| until_nul(&block[157..257]).to_vec());
            let mode = number(&block[100..108])?.min(u64::from(u32::MAX)) as u32;
            let mtime = number(&block[136..148]).unwrap_or(0);
            self.left = size;
            self.padding = pad_of(size);
            return Ok(Some(Entry {
                kind,
                path,
                link,
                mode,
                mtime,
                size,
            }));
        }
    }

    /// The stream, at whatever point reading stopped.
    pub fn into_inner(self) -> R {
        self.input
    }

    /// The data of the member [`Reader::next`] returned last. It ends after
    /// the member's declared size.
    pub fn data(&mut self) -> Data<'_, R> {
        Data { reader: self }
    }

    fn skip_rest(&mut self) -> Result<(), Error> {
        let mut skip = self.left + self.padding;
        let mut buffer = [0u8; 8192];
        while skip > 0 {
            let want = skip.min(buffer.len() as u64) as usize;
            let got = match self.input.read(&mut buffer[..want]) {
                Ok(0) => return Err(Error::Format("the stream ends inside a member".into())),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Error::Io(e)),
            };
            skip -= got as u64;
        }
        self.left = 0;
        self.padding = 0;
        Ok(())
    }

    /// Reads a whole block. `false` when the stream ended before its first
    /// byte, which is where an archive without its zero blocks ends.
    fn read_block(&mut self, block: &mut [u8; BLOCK]) -> Result<bool, Error> {
        let mut have = 0;
        while have < BLOCK {
            match self.input.read(&mut block[have..]) {
                Ok(0) if have == 0 => return Ok(false),
                Ok(0) => return Err(Error::Format("the stream ends inside a header".into())),
                Ok(n) => have += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Ok(true)
    }
}

/// The data of one member, from [`Reader::data`].
pub struct Data<'a, R: Read> {
    reader: &'a mut Reader<R>,
}

impl<R: Read> Read for Data<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let left = self.reader.left;
        if left == 0 || buffer.is_empty() {
            return Ok(0);
        }
        let want = (buffer.len() as u64).min(left) as usize;
        let got = self.reader.input.read(&mut buffer[..want])?;
        if got == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the stream ends inside a member",
            ));
        }
        self.reader.left -= got as u64;
        Ok(got)
    }
}

fn truncated(e: io::Error) -> Error {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        Error::Format("the stream ends inside a member".into())
    } else {
        Error::Io(e)
    }
}

fn pad_of(size: u64) -> u64 {
    (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64
}

fn until_nul(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&b| b == 0) {
        Some(end) => &bytes[..end],
        None => bytes,
    }
}

fn check_sum(block: &[u8; BLOCK]) -> Result<(), Error> {
    let stored = number(&block[148..156])?;
    let mut unsigned: u64 = 0;
    let mut signed: i64 = 0;
    for (at, &byte) in block.iter().enumerate() {
        let byte = if (148..156).contains(&at) { b' ' } else { byte };
        unsigned += u64::from(byte);
        signed += i64::from(byte as i8);
    }
    if stored == unsigned || i64::try_from(stored).is_ok_and(|s| s == signed) {
        Ok(())
    } else {
        Err(Error::Format(format!(
            "a header's checksum is {stored}, and its bytes add up to {unsigned}"
        )))
    }
}

/// A numeric field: octal digits with spaces or NULs around them, or base
/// 256 when the high bit of the first byte is set.
fn number(field: &[u8]) -> Result<u64, Error> {
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        if field[0] & 0x40 != 0 {
            return Err(Error::Format("a negative number in a header".into()));
        }
        let mut value: u64 = u64::from(field[0] & 0x3f);
        for &byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(byte)))
                .ok_or_else(|| Error::Format("a number in a header is too large".into()))?;
        }
        return Ok(value);
    }
    let text = field
        .iter()
        .copied()
        .skip_while(|&b| b == b' ')
        .take_while(|&b| b != 0 && b != b' ');
    let mut value: u64 = 0;
    for byte in text {
        if !(b'0'..=b'7').contains(&byte) {
            return Err(Error::Format(format!(
                "a header field holds {:?}, which is not an octal number",
                String::from_utf8_lossy(field)
            )));
        }
        value = value
            .checked_mul(8)
            .and_then(|v| v.checked_add(u64::from(byte - b'0')))
            .ok_or_else(|| Error::Format("a number in a header is too large".into()))?;
    }
    Ok(value)
}

/// Reads the records of a pax header into `over`. Keys other than path,
/// linkpath and size are read and dropped.
fn parse_pax(mut data: &[u8], over: &mut Overrides) -> Result<(), Error> {
    let bad = || Error::Format("a pax header is malformed".into());
    while !data.is_empty() {
        if data.iter().all(|&b| b == 0) {
            break;
        }
        let space = data.iter().position(|&b| b == b' ').ok_or_else(bad)?;
        let length: usize = std::str::from_utf8(&data[..space])
            .ok()
            .and_then(|digits| digits.parse().ok())
            .ok_or_else(bad)?;
        if length <= space + 1 || length > data.len() || data[length - 1] != b'\n' {
            return Err(bad());
        }
        let record = &data[space + 1..length - 1];
        let equals = record.iter().position(|&b| b == b'=').ok_or_else(bad)?;
        let (key, value) = (&record[..equals], &record[equals + 1..]);
        match key {
            b"path" => over.path = Some(value.to_vec()),
            b"linkpath" => over.link = Some(value.to_vec()),
            b"size" => {
                over.size = Some(
                    std::str::from_utf8(value)
                        .ok()
                        .and_then(|digits| digits.parse().ok())
                        .ok_or_else(bad)?,
                )
            }
            _ => {}
        }
        data = &data[length..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn archive(build: impl FnOnce(&mut Writer<Vec<u8>>)) -> Vec<u8> {
        let mut writer = Writer::new(Vec::new());
        build(&mut writer);
        writer.finish().unwrap()
    }

    fn read_all(bytes: &[u8]) -> Result<Vec<(Entry, Vec<u8>)>, Error> {
        let mut reader = Reader::new(Cursor::new(bytes));
        let mut all = Vec::new();
        while let Some(entry) = reader.next()? {
            let mut data = Vec::new();
            reader.data().read_to_end(&mut data)?;
            all.push((entry, data));
        }
        Ok(all)
    }

    #[test]
    fn what_is_written_is_read_back() {
        let sizes = [0usize, 1, 511, 512, 513, 1024, 70_000];
        let bytes = archive(|w| {
            w.dir(b".", 0o755, 7).unwrap();
            w.dir(b"sub", 0o700, 8).unwrap();
            for size in sizes {
                let content: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
                let name = format!("sub/f{size}");
                w.file(name.as_bytes(), 0o640, 9, size as u64, &mut &content[..])
                    .unwrap();
            }
            w.symlink(b"sub/link", b"../elsewhere", 10).unwrap();
        });
        assert_eq!(bytes.len() % BLOCK, 0);
        let all = read_all(&bytes).unwrap();
        assert_eq!(all.len(), 3 + sizes.len());
        assert_eq!(all[0].0.kind, Kind::Dir);
        assert_eq!(all[0].0.path, b".");
        assert_eq!(all[1].0.path, b"sub");
        assert_eq!(all[1].0.mode, 0o700);
        for (n, size) in sizes.iter().enumerate() {
            let (entry, data) = &all[2 + n];
            assert_eq!(entry.kind, Kind::File);
            assert_eq!(entry.path, format!("sub/f{size}").as_bytes());
            assert_eq!(entry.size, *size as u64);
            assert_eq!((entry.mode, entry.mtime), (0o640, 9));
            let expected: Vec<u8> = (0..*size).map(|i| (i % 251) as u8).collect();
            assert_eq!(data, &expected);
        }
        let link = &all.last().unwrap().0;
        assert_eq!(
            (link.kind, &link.link[..]),
            (Kind::Symlink, &b"../elsewhere"[..])
        );
    }

    #[test]
    fn long_paths_and_targets_go_through_pax_and_the_limits_hold() {
        let long = vec![b'a'; 150];
        let target = vec![b'b'; 300];
        let bytes = archive(|w| {
            w.file(&long, 0o644, 0, 3, &mut &b"abc"[..]).unwrap();
            w.symlink(b"l", &target, 0).unwrap();
        });
        let all = read_all(&bytes).unwrap();
        assert_eq!(all[0].0.path, long);
        assert_eq!(all[0].1, b"abc");
        assert_eq!(all[1].0.link, target);

        // A path of 5000 bytes is written, and the unpacker refuses it.
        let huge = vec![b'c'; 5000];
        let bytes = archive(|w| {
            w.file(&huge, 0o644, 0, 0, &mut io::empty()).unwrap();
        });
        assert_eq!(read_all(&bytes).unwrap()[0].0.path.len(), 5000);
    }

    #[test]
    fn a_size_of_8_gib_or_more_is_carried_and_read() {
        let size = 9u64 << 30;
        // Only the header: the data is never written here.
        let mut header = Vec::new();
        {
            let mut writer = Writer::new(&mut header);
            writer.header(b'0', b"big", b"", 0o644, 0, size).unwrap();
        }
        let mut reader = Reader::new(Cursor::new(header.clone()));
        let entry = reader.next().unwrap().unwrap();
        assert_eq!(entry.size, size);
        // The base-256 field alone, as another tar writes it.
        let block = ustar(b'0', b"big", b"", 0o644, 0, size);
        let mut reader = Reader::new(Cursor::new(block.to_vec()));
        assert_eq!(reader.next().unwrap().unwrap().size, size);
        // And a stream that stops inside the data says so.
        let mut reader = Reader::new(Cursor::new(header));
        reader.next().unwrap();
        let mut sink = Vec::new();
        assert!(reader.data().take(4096).read_to_end(&mut sink).is_err());
    }

    #[test]
    fn a_damaged_header_or_a_short_stream_is_refused() {
        let bytes = archive(|w| {
            w.file(b"f", 0o644, 0, 600, &mut &[1u8; 600][..]).unwrap();
        });
        let mut bad = bytes.clone();
        bad[0] = b'g';
        assert!(matches!(read_all(&bad), Err(Error::Format(m)) if m.contains("checksum")));
        // Cut inside the data.
        assert!(read_all(&bytes[..700]).is_err());
        // Cut inside a header.
        assert!(matches!(read_all(&bytes[..300]), Err(Error::Format(_))));
        // Cut where a header would start: an archive without its end.
        assert_eq!(read_all(&bytes[..BLOCK * 3]).unwrap().len(), 1);
    }

    #[test]
    fn gnu_long_names_and_unknown_types_are_read() {
        let mut bytes = Vec::new();
        let name = vec![b'n'; 200];
        let mut long = ustar(b'L', b"././@LongLink", b"", 0o644, 0, name.len() as u64 + 1);
        long[148..156].fill(b' ');
        let sum: u32 = long.iter().map(|&b| u32::from(b)).sum();
        long[148..154].copy_from_slice(format!("{sum:06o}").as_bytes());
        long[154] = 0;
        bytes.extend(long);
        let mut data = name.clone();
        data.push(0);
        data.resize(BLOCK, 0);
        bytes.extend(data);
        bytes.extend(ustar(b'0', b"short", b"", 0o600, 0, 0));
        bytes.extend(ustar(b'3', b"dev", b"", 0o600, 0, 0));
        bytes.extend([0u8; 1024]);
        let all = read_all(&bytes).unwrap();
        assert_eq!(all[0].0.path, name);
        assert_eq!(all[1].0.kind, Kind::Other(b'3'));
    }

    #[test]
    fn an_oversized_pax_header_is_refused_before_it_is_read() {
        let mut bytes = ustar(b'x', b"pax", b"", 0o644, 0, MAX_PAX_BYTES + 1).to_vec();
        bytes.extend([0u8; 1024]);
        assert!(matches!(read_all(&bytes), Err(Error::Format(m)) if m.contains("extended")));
    }

    #[test]
    fn pax_records_count_their_own_length() {
        for value in [&b""[..], &b"x"[..], &[b'y'; 95][..], &[b'z'; 994][..]] {
            let record = pax_record(b"path", value);
            let space = record.iter().position(|&b| b == b' ').unwrap();
            let length: usize = std::str::from_utf8(&record[..space])
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(length, record.len());
        }
    }

    #[test]
    fn a_file_that_shrinks_or_grows_keeps_the_archive_valid() {
        let bytes = archive(|w| {
            assert_eq!(
                w.file(b"short", 0o644, 0, 1000, &mut &[7u8; 10][..])
                    .unwrap(),
                10
            );
            assert_eq!(
                w.file(b"long", 0o644, 0, 5, &mut &[8u8; 100][..]).unwrap(),
                5
            );
            w.file(b"after", 0o644, 0, 1, &mut &b"!"[..]).unwrap();
        });
        let all = read_all(&bytes).unwrap();
        assert_eq!(all[0].1.len(), 1000);
        assert_eq!(&all[0].1[..10], &[7u8; 10]);
        assert!(all[0].1[10..].iter().all(|&b| b == 0));
        assert_eq!(all[1].1, [8u8; 5]);
        assert_eq!(all[2].1, b"!");
    }
}
