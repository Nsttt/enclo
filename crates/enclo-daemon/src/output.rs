//! Reading a command's output files in bounded pieces.
//!
//! The shim appends to `stdout` and `stderr` in the exec directory while the
//! command runs. The guest decides how much lands there, up to the output
//! limit, so nothing here reads a whole file because it is there. There are
//! two ways to read:
//!
//! - [`copy_new`] streams what was added since an offset, through a fixed
//!   buffer. `enclo exec` uses it to follow a running command.
//! - [`read_window`] returns what was added since an offset as bytes in
//!   memory, never more than a given size: when there is more, it keeps the
//!   start and the end and counts what it left out. The MCP server needs
//!   that shape, since a tool result has to stay small.
//!
//! This file does not decide what the limits are, and it does not interpret
//! the bytes. Output is whatever the guest wrote. Turning it into text is
//! [`Window::to_text`], which replaces what is not UTF-8.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// The read buffer. One `ExecOutput` frame carries at most this much.
const CHUNK: usize = 64 * 1024;

/// Opens an output file. A file that does not exist yet is not an error: the
/// shim creates it when the command starts.
fn open(path: &Path) -> io::Result<Option<File>> {
    match File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Copies what `path` holds past `*offset` to `sink`, at most `budget` bytes,
/// and moves the offset along. Returns how many bytes it copied. Memory use
/// is one buffer, however much there is to copy.
pub fn copy_new(
    path: &Path,
    offset: &mut u64,
    sink: &mut dyn Write,
    budget: u64,
) -> io::Result<u64> {
    let Some(mut file) = open(path)? else {
        return Ok(0);
    };
    file.seek(SeekFrom::Start(*offset))?;
    let mut buf = vec![0u8; CHUNK];
    let mut copied = 0u64;
    while copied < budget {
        let want = (budget - copied).min(CHUNK as u64) as usize;
        let n = match file.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        sink.write_all(&buf[..n])?;
        copied += n as u64;
        *offset += n as u64;
    }
    if copied > 0 {
        sink.flush()?;
    }
    Ok(copied)
}

/// A stretch of output that fits in memory. When the stretch was longer than
/// the cap, `head` is its start, `tail` is its end and `omitted` is the
/// number of bytes between them that were not read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub head: Vec<u8>,
    pub tail: Vec<u8>,
    pub omitted: u64,
    /// The file offset just past this window. Pass it as `from` next time to
    /// get only what is new.
    pub end: u64,
}

impl Window {
    pub fn is_empty(&self) -> bool {
        self.head.is_empty() && self.tail.is_empty() && self.omitted == 0
    }

    /// How many bytes the window stands for, read or not.
    pub fn total(&self) -> u64 {
        self.head.len() as u64 + self.tail.len() as u64 + self.omitted
    }

    /// The window as text. Bytes that are not UTF-8 are replaced, not
    /// rejected, and a line in the middle says how much was left out.
    pub fn to_text(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.head).into_owned();
        if self.omitted > 0 {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("[... {} bytes left out ...]\n", self.omitted));
        }
        text.push_str(&String::from_utf8_lossy(&self.tail));
        text
    }
}

/// How a stretch of `len` bytes is cut to fit in `max`: the sizes of the
/// part kept from the start and the part kept from the end.
fn split(len: u64, max: usize) -> (usize, usize) {
    if len <= max as u64 {
        return (len as usize, 0);
    }
    let head = max / 2;
    (head, max - head)
}

/// Reads what `path` holds past `from`, keeping at most `max` bytes.
pub fn read_window(path: &Path, from: u64, max: usize) -> io::Result<Window> {
    let Some(mut file) = open(path)? else {
        return Ok(Window {
            end: from,
            ..Window::default()
        });
    };
    // The length is taken once. A command that is still writing may add
    // more while this reads, and that part belongs to the next call.
    let end = file.metadata()?.len().max(from);
    let len = end - from;
    let (head_len, tail_len) = split(len, max);

    let mut head = vec![0u8; head_len];
    file.seek(SeekFrom::Start(from))?;
    file.read_exact(&mut head)?;
    let mut tail = vec![0u8; tail_len];
    file.seek(SeekFrom::Start(end - tail_len as u64))?;
    file.read_exact(&mut tail)?;

    Ok(Window {
        head,
        tail,
        omitted: len - head_len as u64 - tail_len as u64,
        end,
    })
}

/// The same cut for bytes that are already in memory.
pub fn cap_middle(data: &[u8], max: usize) -> Window {
    let (head_len, tail_len) = split(data.len() as u64, max);
    Window {
        head: data[..head_len].to_vec(),
        tail: data[data.len() - tail_len..].to_vec(),
        omitted: (data.len() - head_len - tail_len) as u64,
        end: data.len() as u64,
    }
}

/// How many bytes at the end of `bytes` are the start of a UTF-8 character
/// whose rest is missing. Zero when the bytes end between characters, or
/// with something that could never become one.
pub fn incomplete_suffix(bytes: &[u8]) -> usize {
    // A character is at most four bytes, so the first byte of a cut one is
    // among the last three.
    for back in 1..=bytes.len().min(3) {
        let byte = bytes[bytes.len() - back];
        if byte & 0xC0 == 0x80 {
            continue;
        }
        let needed = match byte {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => 1,
        };
        return if needed > back { back } else { 0 };
    }
    0
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn output_within_the_cap_is_returned_whole() {
        let window = cap_middle(b"hello", 5);
        assert_eq!(window.head, b"hello");
        assert!(window.tail.is_empty());
        assert_eq!((window.omitted, window.end, window.total()), (0, 5, 5));
        assert_eq!(window.to_text(), "hello");
    }

    #[test]
    fn output_over_the_cap_keeps_the_start_and_the_end() {
        let window = cap_middle(b"0123456789", 4);
        assert_eq!(window.head, b"01");
        assert_eq!(window.tail, b"89");
        assert_eq!((window.omitted, window.total()), (6, 10));
        assert_eq!(window.to_text(), "01\n[... 6 bytes left out ...]\n89");

        // An odd cap gives the spare byte to the end.
        let window = cap_middle(b"0123456789", 5);
        assert_eq!(
            (window.head.as_slice(), window.tail.as_slice()),
            (&b"01"[..], &b"789"[..])
        );
    }

    #[test]
    fn a_cap_of_zero_keeps_nothing_and_still_counts() {
        let window = cap_middle(b"abc", 0);
        assert!(window.head.is_empty() && window.tail.is_empty());
        assert_eq!(window.omitted, 3);
        assert!(!window.is_empty());
        assert!(cap_middle(b"", 0).is_empty());
    }

    #[test]
    fn bytes_that_are_not_utf8_are_replaced() {
        let window = cap_middle(b"ok \xff\xfe end", 100);
        assert_eq!(window.to_text(), "ok \u{fffd}\u{fffd} end");
    }

    #[test]
    fn a_window_starts_where_the_last_one_ended() {
        let tmp = TempDir::new("window");
        let path = tmp.path().join("stdout");

        // Not created yet: nothing to read, and the offset stays put.
        let window = read_window(&path, 0, 100).unwrap();
        assert!(window.is_empty());
        assert_eq!(window.end, 0);

        fs::write(&path, b"first\n").unwrap();
        let first = read_window(&path, 0, 100).unwrap();
        assert_eq!((first.head.as_slice(), first.end), (&b"first\n"[..], 6));

        fs::write(&path, b"first\nsecond\n").unwrap();
        let second = read_window(&path, first.end, 100).unwrap();
        assert_eq!((second.head.as_slice(), second.end), (&b"second\n"[..], 13));

        // Nothing new.
        let third = read_window(&path, second.end, 100).unwrap();
        assert!(third.is_empty());
        assert_eq!(third.end, 13);
    }

    #[test]
    fn a_window_over_a_large_file_reads_only_its_two_ends() {
        let tmp = TempDir::new("window-large");
        let path = tmp.path().join("stdout");
        let mut content = vec![b'.'; 3 * 1024 * 1024];
        content[..5].copy_from_slice(b"START");
        let len = content.len();
        content[len - 3..].copy_from_slice(b"END");
        fs::write(&path, &content).unwrap();

        let window = read_window(&path, 0, 1000).unwrap();
        assert_eq!(window.head.len() + window.tail.len(), 1000);
        assert!(window.head.starts_with(b"START"));
        assert!(window.tail.ends_with(b"END"));
        assert_eq!(window.total(), len as u64);
        assert_eq!(window.end, len as u64);
        let text = window.to_text();
        assert!(text.contains("bytes left out"), "{text}");
    }

    #[test]
    fn an_offset_past_the_end_reads_nothing() {
        let tmp = TempDir::new("window-past");
        let path = tmp.path().join("stdout");
        fs::write(&path, b"abc").unwrap();
        let window = read_window(&path, 10, 100).unwrap();
        assert!(window.is_empty());
        assert_eq!(window.end, 10);
    }

    #[test]
    fn following_copies_only_what_is_new_and_respects_the_budget() {
        let tmp = TempDir::new("copy-new");
        let path = tmp.path().join("stdout");
        let mut offset = 0;
        let mut sink = Vec::new();

        assert_eq!(copy_new(&path, &mut offset, &mut sink, 1 << 20).unwrap(), 0);

        fs::write(&path, b"one two ").unwrap();
        assert_eq!(copy_new(&path, &mut offset, &mut sink, 4).unwrap(), 4);
        assert_eq!((sink.as_slice(), offset), (&b"one "[..], 4));
        assert_eq!(copy_new(&path, &mut offset, &mut sink, 1 << 20).unwrap(), 4);

        fs::write(&path, b"one two three").unwrap();
        assert_eq!(copy_new(&path, &mut offset, &mut sink, 1 << 20).unwrap(), 5);
        assert_eq!(sink, b"one two three");
        assert_eq!(copy_new(&path, &mut offset, &mut sink, 1 << 20).unwrap(), 0);
    }
}
