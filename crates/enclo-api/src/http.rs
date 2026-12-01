//! Just enough HTTP/1.1 for a client of the daemon: a request head, a body
//! of known length or chunked, and a response read by `Content-Length`,
//! chunks, or to the end of the connection.
//!
//! Every connection carries one request, with `Connection: close`, so
//! nothing here keeps a connection alive or pipelines. The peer is the
//! daemon of the same user, but a response is still read with bounds: a
//! head larger than [`MAX_HEAD`] is an error, and so is a chunk size that is
//! not hex.
//!
//! What this file leaves out: TLS, redirects, `100-continue`, trailers and
//! compression, none of which the daemon sends.

use std::io::{self, BufRead, Read, Write};

/// The largest response head read.
pub const MAX_HEAD: usize = 64 * 1024;

/// Writes a request head. `headers` come after `Host`, `User-Agent` and
/// `Connection`.
pub fn write_head(
    w: &mut dyn Write,
    method: &str,
    target: &str,
    headers: &[(&str, String)],
) -> io::Result<()> {
    let mut head = format!(
        "{method} {target} HTTP/1.1\r\nHost: enclo\r\nUser-Agent: enclo/{}\r\nConnection: close\r\n",
        env!("CARGO_PKG_VERSION")
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())
}

/// A request body sent in chunks, for one whose length is not known before
/// it is made. [`ChunkedWriter::finish`] writes the last chunk.
pub struct ChunkedWriter<W: Write> {
    inner: W,
}

impl<W: Write> ChunkedWriter<W> {
    pub fn new(inner: W) -> ChunkedWriter<W> {
        ChunkedWriter { inner }
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.inner.write_all(b"0\r\n\r\n")?;
        self.inner.flush()?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for ChunkedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        write!(self.inner, "{:x}\r\n", buf.len())?;
        self.inner.write_all(buf)?;
        self.inner.write_all(b"\r\n")?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A response whose head has been read. Its body is read through
/// [`Response::body`].
pub struct Response<R: BufRead> {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    body: Body<R>,
}

impl<R: BufRead> Response<R> {
    /// Reads a response head from `r`.
    pub fn read(mut r: R) -> io::Result<Response<R>> {
        let mut head = Vec::new();
        loop {
            let before = head.len();
            let n = r.read_until(b'\n', &mut head)?;
            if n == 0 {
                return Err(invalid("the connection closed before a response"));
            }
            if head.len() > MAX_HEAD {
                return Err(invalid("a response head that is too large"));
            }
            let line = &head[before..];
            if line == b"\r\n" || line == b"\n" {
                break;
            }
        }
        let text =
            String::from_utf8(head).map_err(|_| invalid("a response head that is not text"))?;
        let mut lines = text.lines();
        let status_line = lines.next().unwrap_or_default();
        let mut parts = status_line.splitn(3, ' ');
        let (version, code) = (parts.next().unwrap_or_default(), parts.next());
        if !version.starts_with("HTTP/1.") {
            return Err(invalid("a response that is not HTTP/1"));
        }
        let status = code
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or_else(|| invalid("a response with no status"))?;
        let headers: Vec<(String, String)> = lines
            .filter(|line| !line.is_empty())
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            })
            .collect();
        let header = |name: &str| {
            headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        };
        let kind = if status == 204 || status == 304 || (100..200).contains(&status) {
            Kind::Length(0)
        } else if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
            Kind::Chunked {
                left: 0,
                done: false,
            }
        } else if let Some(length) = header("content-length") {
            Kind::Length(
                length
                    .parse()
                    .map_err(|_| invalid("a Content-Length that is not a number"))?,
            )
        } else {
            Kind::ToEnd
        };
        Ok(Response {
            status,
            body: Body { inner: r, kind },
            headers,
        })
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn body(&mut self) -> &mut Body<R> {
        &mut self.body
    }

    /// The whole body, at most `max` bytes.
    pub fn bytes(&mut self, max: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        (&mut self.body)
            .take(max as u64 + 1)
            .read_to_end(&mut out)?;
        if out.len() > max {
            return Err(invalid("a response body that is too large"));
        }
        Ok(out)
    }
}

enum Kind {
    Length(u64),
    Chunked { left: u64, done: bool },
    ToEnd,
}

/// The body of a [`Response`].
pub struct Body<R: BufRead> {
    inner: R,
    kind: Kind,
}

impl<R: BufRead> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match &mut self.kind {
            Kind::Length(0) => Ok(0),
            Kind::Length(left) => {
                let want = (*left).min(buf.len() as u64) as usize;
                let n = self.inner.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                *left -= n as u64;
                Ok(n)
            }
            Kind::ToEnd => self.inner.read(buf),
            Kind::Chunked { left, done } => {
                if *done {
                    return Ok(0);
                }
                if *left == 0 {
                    let size = read_chunk_size(&mut self.inner)?;
                    if size == 0 {
                        // Trailers, then the empty line.
                        loop {
                            let mut line = Vec::new();
                            self.inner.read_until(b'\n', &mut line)?;
                            if line.is_empty() || line == b"\r\n" || line == b"\n" {
                                break;
                            }
                        }
                        *done = true;
                        return Ok(0);
                    }
                    *left = size;
                }
                let want = (*left).min(buf.len() as u64) as usize;
                let n = self.inner.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                *left -= n as u64;
                if *left == 0 {
                    let mut crlf = [0u8; 2];
                    self.inner.read_exact(&mut crlf)?;
                    if &crlf != b"\r\n" {
                        return Err(invalid("a chunk that does not end in CRLF"));
                    }
                }
                Ok(n)
            }
        }
    }
}

fn read_chunk_size(r: &mut impl BufRead) -> io::Result<u64> {
    let mut line = Vec::new();
    r.by_ref().take(1024).read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let text = std::str::from_utf8(&line).map_err(|_| invalid("a chunk size that is not text"))?;
    let size = text.trim().split(';').next().unwrap_or_default();
    u64::from_str_radix(size, 16).map_err(|_| invalid("a chunk size that is not hex"))
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the daemon sent {what}"),
    )
}

/// `text` with every byte that is not unreserved percent-encoded, for a
/// query value or a path segment.
pub fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn read_all(raw: &[u8]) -> (u16, Vec<u8>) {
        let mut response = Response::read(Cursor::new(raw.to_vec())).unwrap();
        let body = response.bytes(1 << 20).unwrap();
        (response.status, body)
    }

    #[test]
    fn a_body_of_known_length_is_read_to_its_length_and_no_further() {
        let (status, body) = read_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA");
        assert_eq!((status, body.as_slice()), (200, &b"hello"[..]));
    }

    #[test]
    fn a_chunked_body_is_joined_and_its_trailers_skipped() {
        let (status, body) = read_all(
            b"HTTP/1.1 201 Created\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\nX-T: 1\r\n\r\n",
        );
        assert_eq!((status, body.as_slice()), (201, &b"abcde"[..]));
    }

    #[test]
    fn a_body_with_neither_runs_to_the_end_of_the_connection() {
        let (_, body) = read_all(b"HTTP/1.1 200 OK\r\n\r\nall of it");
        assert_eq!(body, b"all of it");
    }

    #[test]
    fn a_body_cut_short_is_an_error_and_not_a_short_read() {
        let mut response = Response::read(Cursor::new(
            b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc".to_vec(),
        ))
        .unwrap();
        assert!(response.bytes(100).is_err());
        let mut response = Response::read(Cursor::new(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n".to_vec(),
        ))
        .unwrap();
        assert!(response.bytes(100).is_err());
    }

    #[test]
    fn a_head_that_never_ends_is_refused() {
        let mut raw = b"HTTP/1.1 200 OK\r\n".to_vec();
        raw.extend(std::iter::repeat_n(b'a', MAX_HEAD + 10));
        assert!(Response::read(Cursor::new(raw)).is_err());
        assert!(Response::read(Cursor::new(b"SSH-2.0\r\n\r\n".to_vec())).is_err());
    }

    #[test]
    fn a_chunked_writer_frames_what_it_is_given_and_ends_with_the_last_chunk() {
        let mut w = ChunkedWriter::new(Vec::new());
        w.write_all(b"hello world, longer than f").unwrap();
        w.write_all(b"").unwrap();
        let out = w.finish().unwrap();
        assert_eq!(out, b"1a\r\nhello world, longer than f\r\n0\r\n\r\n");
    }

    #[test]
    fn a_path_is_encoded_with_its_slashes_kept() {
        assert_eq!(encode("/root/a b&c=d"), "/root/a%20b%26c%3Dd");
    }
}
