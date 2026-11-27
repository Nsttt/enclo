//! Base64 with the standard alphabet and `=` padding, as `base64(1)` reads
//! and writes it.
//!
//! The agent protocol has no stdin for a command and no file transfer, so a
//! file travels into a sandbox as command arguments and comes back as command
//! output. Arguments cannot hold a NUL byte and output is safest as plain
//! ASCII, so both directions are base64. See `transfer.rs`.
//!
//! The workspace has no base64 crate and this is all of one that is needed:
//! one alphabet, whole buffers, no streaming. The decoder is strict, because
//! what it decodes was written by a guest: anything that is not base64 or
//! white space is an error, not something to skip.

use std::fmt;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const PAD: u8 = b'=';

/// How many characters `encode` returns for `len` bytes.
pub const fn encoded_len(len: usize) -> usize {
    len.div_ceil(3) * 4
}

pub fn encode(data: &[u8]) -> String {
    let mut out = Vec::with_capacity(encoded_len(data.len()));
    for group in data.chunks(3) {
        let bits = match *group {
            [a, b, c] => (a as u32) << 16 | (b as u32) << 8 | c as u32,
            [a, b] => (a as u32) << 16 | (b as u32) << 8,
            [a] => (a as u32) << 16,
            _ => unreachable!("chunks(3) yields one to three bytes"),
        };
        let sextet = |shift: u32| ALPHABET[(bits >> shift & 0x3f) as usize];
        out.push(sextet(18));
        out.push(sextet(12));
        out.push(if group.len() > 1 { sextet(6) } else { PAD });
        out.push(if group.len() > 2 { sextet(0) } else { PAD });
    }
    // Every byte pushed came from the alphabet or is the padding character.
    String::from_utf8(out).expect("base64 is ASCII")
}

/// Why a text is not base64.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// A byte that is neither in the alphabet, nor padding, nor white space.
    BadByte(u8),
    /// The characters do not come in groups of four.
    BadLength,
    /// Padding anywhere but at the very end, or more of it than two.
    BadPadding,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::BadByte(byte) => write!(f, "byte {byte:#04x} is not base64"),
            DecodeError::BadLength => f.write_str("the base64 text is cut short"),
            DecodeError::BadPadding => f.write_str("the base64 padding is in the wrong place"),
        }
    }
}

impl std::error::Error for DecodeError {}

fn value_of(byte: u8) -> Option<u32> {
    Some(match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    } as u32)
}

/// Decodes base64. ASCII white space between characters is skipped, since
/// `base64(1)` breaks its output into lines.
pub fn decode(text: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut group = [0u32; 4];
    let mut filled = 0;
    let mut padding = 0;
    let mut finished = false;
    for &byte in text {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if finished {
            // Something follows a group that ended with padding.
            return Err(match value_of(byte) {
                Some(_) => DecodeError::BadPadding,
                None if byte == PAD => DecodeError::BadPadding,
                None => DecodeError::BadByte(byte),
            });
        }
        if byte == PAD {
            if filled < 2 {
                return Err(DecodeError::BadPadding);
            }
            padding += 1;
            group[filled] = 0;
        } else {
            if padding > 0 {
                return Err(DecodeError::BadPadding);
            }
            group[filled] = value_of(byte).ok_or(DecodeError::BadByte(byte))?;
        }
        filled += 1;
        if filled == 4 {
            let bits = group[0] << 18 | group[1] << 12 | group[2] << 6 | group[3];
            out.push((bits >> 16) as u8);
            if padding < 2 {
                out.push((bits >> 8) as u8);
            }
            if padding < 1 {
                out.push(bits as u8);
            }
            finished = padding > 0;
            filled = 0;
            padding = 0;
        }
    }
    if filled != 0 {
        return Err(DecodeError::BadLength);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rfc_examples_encode_and_decode() {
        // The test vectors of RFC 4648, section 10.
        let vectors = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (plain, coded) in vectors {
            assert_eq!(encode(plain.as_bytes()), coded);
            assert_eq!(decode(coded.as_bytes()).unwrap(), plain.as_bytes());
            assert_eq!(encoded_len(plain.len()), coded.len());
        }
    }

    #[test]
    fn every_byte_value_survives_at_every_length() {
        let all: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        for len in 0..all.len() {
            let coded = encode(&all[..len]);
            assert!(
                coded
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
            );
            assert_eq!(
                decode(coded.as_bytes()).unwrap(),
                &all[..len],
                "length {len}"
            );
        }
    }

    #[test]
    fn line_breaks_are_skipped() {
        // What busybox `base64` prints for "hello world, hello sandbox".
        let wrapped = b"aGVsbG8gd29ybGQs\r\nIGhlbGxvIHNh\n bmRib3g=\n";
        assert_eq!(decode(wrapped).unwrap(), b"hello world, hello sandbox");
        assert_eq!(decode(b" \n\t").unwrap(), b"");
    }

    #[test]
    fn what_is_not_base64_is_refused() {
        assert_eq!(decode(b"Zm9v!A=="), Err(DecodeError::BadByte(b'!')));
        assert_eq!(decode(b"Zm9v\0"), Err(DecodeError::BadByte(0)));
        assert_eq!(decode(b"Zm9"), Err(DecodeError::BadLength));
        assert_eq!(decode(b"Z"), Err(DecodeError::BadLength));
        // Padding in the middle, too early, too much, or followed by more.
        assert_eq!(decode(b"Zg==Zg=="), Err(DecodeError::BadPadding));
        assert_eq!(decode(b"Z==="), Err(DecodeError::BadPadding));
        assert_eq!(decode(b"===="), Err(DecodeError::BadPadding));
        assert_eq!(decode(b"Zm=v"), Err(DecodeError::BadPadding));
        assert_eq!(decode(b"Zm8=="), Err(DecodeError::BadPadding));
        assert!(DecodeError::BadByte(b'!').to_string().contains("0x21"));
    }
}
