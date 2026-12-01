//! Flattening an image's layers into one tar stream, which `mkfs.erofs`
//! turns into the root image.
//!
//! Each layer is a tar stream that changes the ones before it, the way an
//! overlay filesystem does. `mkfs.erofs` in tar mode reads one stream and
//! knows nothing of layers, so this applies them first, in two passes:
//!
//! 1. [`plan`] reads every layer's headers and skips its data. It works out
//!    which member is left at each path once every layer is applied:
//!    - `.wh.NAME` removes `NAME`, and everything under it, from the layers
//!      below,
//!    - `.wh..wh..opq` in a directory removes what the layers below had in
//!      it,
//!    - a file in place of a directory removes the directory's contents,
//!      and a directory in place of a directory takes over its metadata
//!      and keeps its contents.
//! 2. [`write`] reads the layers again and copies the members that are left
//!    to one stream, record for record, so whatever a member carries comes
//!    through: modes, owners, times, and extended attributes in pax
//!    records, `security.capability` among them.
//!
//! Two things are changed on the way:
//!
//! - POSIX ACLs are dropped. The x86-64 guest kernel has no ext4 ACLs, so
//!   overlayfs could not copy up a file that carries one. 03-storage has
//!   the reason.
//! - A hard link whose target a later layer replaced or removed becomes a
//!   copy of what it pointed to when it was made, since a link to the path
//!   would now point at something else. Its target's data is kept aside on
//!   the first pass's second read. A link to a path that never existed is
//!   dropped.
//!
//! What it leaves out: tar's sparse files, and global pax headers, which
//! are dropped. Paths with `..` in them are dropped.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

const BLOCK: usize = 512;

/// A member: which layer, and its place in that layer.
type Key = (usize, usize);

/// What [`write`] did, for a log line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub members: u64,
    pub whiteouts: u64,
    pub acls_dropped: u64,
    pub links_copied: u64,
    pub links_dropped: u64,
    pub unsafe_paths: u64,
}

/// Opens a layer blob, gzip, zstd or plain, by its first bytes.
pub fn open_layer(path: &Path) -> Result<Box<dyn Read>> {
    let mut file = BufReader::with_capacity(
        256 * 1024,
        File::open(path).with_context(|| format!("opening {}", path.display()))?,
    );
    let mut magic = [0u8; 4];
    let n = read_up_to(&mut file, &mut magic)?;
    let head = io::Cursor::new(magic[..n].to_vec());
    let joined = head.chain(file);
    Ok(match &magic[..n] {
        [0x1f, 0x8b, ..] => Box::new(flate2::read::MultiGzDecoder::new(joined)),
        [0x28, 0xb5, 0x2f, 0xfd] => Box::new(
            ruzstd::decoding::StreamingDecoder::new(joined)
                .map_err(|e| anyhow::anyhow!("{}: not a zstd stream: {e}", path.display()))?,
        ),
        _ => Box::new(joined),
    })
}

fn read_up_to(input: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// One member's headers, as read.
struct Member {
    /// Its pax records, with any GNU long name or link folded in.
    pax: Vec<(String, Vec<u8>)>,
    /// The main header block.
    header: [u8; BLOCK],
    path: String,
    link: String,
    /// The bytes of data that follow the header.
    size: u64,
}

impl Member {
    fn typeflag(&self) -> u8 {
        self.header[156]
    }
    fn is_dir(&self) -> bool {
        self.typeflag() == b'5'
    }
    fn is_hardlink(&self) -> bool {
        self.typeflag() == b'1'
    }
}

/// Reads tar members from a stream, one at a time.
struct Members<R: Read> {
    input: R,
    /// Data of the last member that was not read yet.
    pending: u64,
}

impl<R: Read> Members<R> {
    fn new(input: R) -> Members<R> {
        Members { input, pending: 0 }
    }

    fn next(&mut self) -> Result<Option<Member>> {
        self.skip_pending()?;
        let mut pax: Vec<(String, Vec<u8>)> = Vec::new();
        let mut long_name: Option<String> = None;
        let mut long_link: Option<String> = None;
        loop {
            let mut header = [0u8; BLOCK];
            if read_up_to(&mut self.input, &mut header)? < BLOCK || header.iter().all(|&b| b == 0) {
                return Ok(None);
            }
            check_checksum(&header)?;
            let size = parse_size(&header[124..136])?;
            match header[156] {
                b'x' => {
                    let data = self.read_data(size)?;
                    for (key, value) in parse_pax(&data)? {
                        pax.retain(|(k, _)| *k != key);
                        pax.push((key, value));
                    }
                }
                b'g' => {
                    self.read_data(size)?;
                }
                b'L' => {
                    let data = self.read_data(size)?;
                    long_name = Some(c_string(&data));
                }
                b'K' => {
                    let data = self.read_data(size)?;
                    long_link = Some(c_string(&data));
                }
                _ => {
                    let pax_value = |key: &str| {
                        pax.iter()
                            .find(|(k, _)| k == key)
                            .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
                    };
                    let path = pax_value("path")
                        .or(long_name)
                        .unwrap_or_else(|| ustar_name(&header));
                    let link = pax_value("linkpath")
                        .or(long_link)
                        .unwrap_or_else(|| c_string(&header[157..257]));
                    let size = match pax_value("size") {
                        Some(text) => text
                            .trim()
                            .parse()
                            .context("a pax size that is not a number")?,
                        None => size,
                    };
                    // Only these carry data, whatever the size field says.
                    let size = if matches!(header[156], b'0' | b'\0' | b'7') {
                        size
                    } else {
                        0
                    };
                    if long_name_used(&pax, &path, &header) {
                        set_pax(&mut pax, "path", path.as_bytes());
                    }
                    if !link.is_empty() && c_string(&header[157..257]) != link {
                        set_pax(&mut pax, "linkpath", link.as_bytes());
                    }
                    self.pending = padded(size);
                    return Ok(Some(Member {
                        pax,
                        header,
                        path,
                        link,
                        size,
                    }));
                }
            }
        }
    }

    fn read_data(&mut self, size: u64) -> Result<Vec<u8>> {
        if size > 1 << 20 {
            bail!("a tar extension header of {size} bytes, more than enclo reads");
        }
        let mut data = vec![0u8; padded(size) as usize];
        if read_up_to(&mut self.input, &mut data)? < data.len() {
            bail!("the layer ends inside a header");
        }
        data.truncate(size as usize);
        Ok(data)
    }

    fn skip_pending(&mut self) -> Result<()> {
        if self.pending > 0 {
            let skipped = io::copy(&mut (&mut self.input).take(self.pending), &mut io::sink())?;
            if skipped < self.pending {
                bail!("the layer ends inside a file");
            }
            self.pending = 0;
        }
        Ok(())
    }

    /// Copies the current member's data, padding included, to `out`.
    fn copy_data(&mut self, out: &mut dyn Write) -> Result<()> {
        let want = self.pending;
        let copied = io::copy(&mut (&mut self.input).take(want), out)?;
        if copied < want {
            bail!("the layer ends inside a file");
        }
        self.pending = 0;
        Ok(())
    }
}

fn long_name_used(pax: &[(String, Vec<u8>)], path: &str, header: &[u8; BLOCK]) -> bool {
    !pax.iter().any(|(k, _)| k == "path") && ustar_name(header) != path
}

fn set_pax(pax: &mut Vec<(String, Vec<u8>)>, key: &str, value: &[u8]) {
    pax.retain(|(k, _)| k != key);
    pax.push((key.to_owned(), value.to_vec()));
}

fn padded(size: u64) -> u64 {
    size.div_ceil(BLOCK as u64) * BLOCK as u64
}

fn c_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn ustar_name(header: &[u8; BLOCK]) -> String {
    let name = c_string(&header[0..100]);
    if &header[257..262] == b"ustar" {
        let prefix = c_string(&header[345..500]);
        if !prefix.is_empty() {
            return format!("{prefix}/{name}");
        }
    }
    name
}

fn parse_size(field: &[u8]) -> Result<u64> {
    if field[0] & 0x80 != 0 {
        // Base-256, big-endian, the first byte's top bit the marker.
        let mut value: u64 = u64::from(field[0] & 0x7f);
        for &b in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(b)))
                .context("a size that does not fit in 64 bits")?;
        }
        return Ok(value);
    }
    let text = c_string(field);
    let text = text.trim_matches(|c: char| c == ' ' || c == '\0');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8)
        .with_context(|| format!("a size field that is not octal: {text:?}"))
}

fn checksum(header: &[u8; BLOCK]) -> u32 {
    header
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                32
            } else {
                u32::from(b)
            }
        })
        .sum()
}

fn check_checksum(header: &[u8; BLOCK]) -> Result<()> {
    let stated = c_string(&header[148..156]);
    let stated = stated.trim_matches(|c: char| c == ' ' || c == '\0');
    let stated = u32::from_str_radix(stated, 8).context("a header checksum that is not octal")?;
    if stated != checksum(header) {
        bail!("a tar header whose checksum does not match: the layer is damaged");
    }
    Ok(())
}

fn set_checksum(header: &mut [u8; BLOCK]) {
    let sum = checksum(header);
    let text = format!("{sum:06o}\0 ");
    header[148..156].copy_from_slice(text.as_bytes());
}

fn set_octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    if text.len() <= width {
        field[..width].copy_from_slice(text.as_bytes());
        field[width] = 0;
    } else {
        // Base-256 for what octal cannot hold.
        let len = field.len();
        field.fill(0);
        let bytes = value.to_be_bytes();
        field[len - 8..].copy_from_slice(&bytes);
        field[0] |= 0x80;
    }
}

fn parse_pax(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut records = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .context("a pax record with no length")?;
        let len: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|s| s.parse().ok())
            .context("a pax record whose length is not a number")?;
        if len <= space + 1 || len > rest.len() || rest[len - 1] != b'\n' {
            bail!("a pax record whose length does not fit it");
        }
        let body = &rest[space + 1..len - 1];
        let eq = body
            .iter()
            .position(|&b| b == b'=')
            .context("a pax record with no =")?;
        let key = String::from_utf8_lossy(&body[..eq]).into_owned();
        records.push((key, body[eq + 1..].to_vec()));
        rest = &rest[len..];
    }
    Ok(records)
}

fn pax_bytes(records: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (key, value) in records {
        let body = key.len() + 1 + value.len() + 1;
        // The length counts its own digits and the space after them.
        let mut len = body + 2;
        while len != body + len.to_string().len() + 1 {
            len = body + len.to_string().len() + 1;
        }
        out.extend_from_slice(format!("{len} {key}=").as_bytes());
        out.extend_from_slice(value);
        out.push(b'\n');
    }
    out
}

fn is_acl(key: &str) -> bool {
    key.starts_with("SCHILY.acl.")
        || key.starts_with("SCHILY.xattr.system.posix_acl_")
        || key.starts_with("LIBARCHIVE.xattr.system.posix_acl_")
}

/// A path made comparable: no leading `./` or `/`, no trailing `/`, no `.`
/// parts. `None` for one with `..` in it.
fn normalize(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

#[derive(Clone, Copy, Debug)]
struct Node {
    key: Key,
    dir: bool,
    /// For a hard link: the member whose data it shares.
    source: Option<Key>,
}

/// What pass one decided.
#[derive(Debug, Default)]
pub struct Plan {
    /// The members that are left.
    survivors: HashSet<Key>,
    /// Hard links to write as copies, and whose data they copy.
    copies: HashMap<Key, Key>,
    /// Hard links to drop: their target never existed.
    dropped: HashSet<Key>,
    whiteouts: u64,
    unsafe_paths: u64,
}

/// Pass one: which member is left at each path. `layers` are the opened
/// layer streams, bottom first.
pub fn plan(layers: Vec<Box<dyn Read>>) -> Result<Plan> {
    let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
    let mut plan = Plan::default();
    for (layer, input) in layers.into_iter().enumerate() {
        let mut members = Members::new(input);
        let mut index = 0;
        while let Some(member) = members.next()? {
            let key = (layer, index);
            index += 1;
            let Some(path) = normalize(&member.path) else {
                plan.unsafe_paths += 1;
                continue;
            };
            let (dir, name) = match path.rsplit_once('/') {
                Some((dir, name)) => (dir.to_owned(), name),
                None => (String::new(), path.as_str()),
            };
            if name == ".wh..wh..opq" {
                plan.whiteouts += 1;
                remove_under(&mut nodes, &dir, Some(layer));
                continue;
            }
            if let Some(hidden) = name.strip_prefix(".wh.") {
                plan.whiteouts += 1;
                let target = if dir.is_empty() {
                    hidden.to_owned()
                } else {
                    format!("{dir}/{hidden}")
                };
                nodes.remove(&target);
                remove_under(&mut nodes, &target, None);
                continue;
            }
            let source = if member.is_hardlink() {
                match normalize(&member.link).and_then(|t| nodes.get(&t).copied()) {
                    Some(target) => Some(target.source.unwrap_or(target.key)),
                    None => {
                        plan.dropped.insert(key);
                        None
                    }
                }
            } else {
                None
            };
            if member.is_hardlink() && source.is_none() {
                continue;
            }
            match nodes.get(&path) {
                Some(old) if old.dir && !member.is_dir() => remove_under(&mut nodes, &path, None),
                _ => {}
            }
            nodes.insert(
                path,
                Node {
                    key,
                    dir: member.is_dir(),
                    source,
                },
            );
            // The member's link target is checked again at the end, once
            // every layer has had its say.
            if member.is_hardlink() {
                plan.copies.insert(key, source.expect("checked above"));
            }
        }
    }
    // A link stays a link only while its target path still holds the very
    // member it was made to. Otherwise it becomes a copy of that member.
    let at_path: HashMap<Key, &String> = nodes.iter().map(|(p, n)| (n.key, p)).collect();
    let mut links = Vec::new();
    for node in nodes.values() {
        plan.survivors.insert(node.key);
        if let Some(source) = node.source {
            links.push((node.key, source));
        }
    }
    plan.copies.clear();
    for (key, source) in links {
        if !at_path.contains_key(&source) {
            plan.copies.insert(key, source);
        }
    }
    Ok(plan)
}

/// Removes what is under `dir`, only from layers below `below` when it is
/// given.
fn remove_under(nodes: &mut BTreeMap<String, Node>, dir: &str, below: Option<usize>) {
    let doomed: Vec<String> = if dir.is_empty() {
        nodes.keys().filter(|k| !k.is_empty()).cloned().collect()
    } else {
        let start = format!("{dir}/");
        let end = format!("{dir}0");
        nodes.range(start..end).map(|(k, _)| k.clone()).collect()
    };
    for path in doomed {
        if below.is_none_or(|layer| nodes[&path].key.0 < layer) {
            nodes.remove(&path);
        }
    }
}

/// Pass two: writes the members `plan` kept, from the same layers opened
/// again, to `out` as one tar stream. `scratch` holds the data of hard
/// links that become copies while it is written.
pub fn write(
    plan: &Plan,
    layers: Vec<Box<dyn Read>>,
    out: &mut dyn Write,
    scratch: &Path,
) -> Result<Summary> {
    let mut summary = Summary {
        whiteouts: plan.whiteouts,
        unsafe_paths: plan.unsafe_paths,
        links_dropped: plan.dropped.len() as u64,
        ..Summary::default()
    };
    let wanted: HashSet<Key> = plan.copies.values().copied().collect();
    let kept = |key: Key| -> PathBuf { scratch.join(format!("{}-{}", key.0, key.1)) };
    for (layer, input) in layers.into_iter().enumerate() {
        let mut members = Members::new(input);
        let mut index = 0;
        while let Some(mut member) = members.next()? {
            let key = (layer, index);
            index += 1;
            let survives = plan.survivors.contains(&key);
            if wanted.contains(&key) {
                // Kept aside for a link that becomes a copy, and written
                // from the copy if it survives too.
                let path = kept(key);
                let mut file =
                    File::create(&path).with_context(|| format!("creating {}", path.display()))?;
                members.copy_data(&mut file)?;
                // Without the tar padding: the data alone.
                file.set_len(member.size)?;
                drop(file);
                if survives {
                    let size = member.size;
                    emit(out, &mut member, &mut summary, |out| {
                        io::copy(&mut File::open(&path)?, out)?;
                        out.write_all(&vec![0u8; (padded(size) - size) as usize])
                    })?;
                }
                continue;
            }
            if !survives {
                continue;
            }
            if let Some(source) = plan.copies.get(&key) {
                let path = kept(*source);
                let size = fs::metadata(&path)
                    .with_context(|| format!("the data a hard link copies, {}", path.display()))?
                    .len();
                member.header[156] = b'0';
                member.header[157..257].fill(0);
                member.pax.retain(|(k, _)| k != "linkpath");
                set_octal(&mut member.header[124..136], size);
                if size >= 8 << 30 {
                    set_pax(&mut member.pax, "size", size.to_string().as_bytes());
                }
                member.size = size;
                summary.links_copied += 1;
                emit(out, &mut member, &mut summary, |out| {
                    let mut file = File::open(&path)?;
                    io::copy(&mut file, out)?;
                    out.write_all(&vec![0u8; (padded(size) - size) as usize])
                })?;
                continue;
            }
            emit(out, &mut member, &mut summary, |out| {
                members
                    .copy_data(out)
                    .map_err(|e| io::Error::other(format!("{e:#}")))
            })?;
        }
    }
    out.write_all(&[0u8; 2 * BLOCK])?;
    Ok(summary)
}

/// Writes a member's pax header, with ACLs dropped, then its header, then
/// its padded data, which `data` writes.
fn emit(
    out: &mut dyn Write,
    member: &mut Member,
    summary: &mut Summary,
    data: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> Result<()> {
    let before = member.pax.len();
    member.pax.retain(|(k, _)| !is_acl(k));
    if member.pax.len() < before {
        summary.acls_dropped += 1;
    }
    if !member.pax.is_empty() {
        let records = pax_bytes(&member.pax);
        let mut header = [0u8; BLOCK];
        let name = b"././@PaxHeader";
        header[..name.len()].copy_from_slice(name);
        set_octal(&mut header[100..108], 0o644);
        set_octal(&mut header[108..116], 0);
        set_octal(&mut header[116..124], 0);
        set_octal(&mut header[124..136], records.len() as u64);
        set_octal(&mut header[136..148], 0);
        header[156] = b'x';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        set_checksum(&mut header);
        out.write_all(&header)?;
        out.write_all(&records)?;
        out.write_all(&vec![
            0u8;
            (padded(records.len() as u64) - records.len() as u64)
                as usize
        ])?;
    }
    set_checksum(&mut member.header);
    out.write_all(&member.header)?;
    if member.size > 0 {
        data(out)?;
    }
    summary.members += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a tar stream from (path, kind, data or link) triples. Kind is
    /// the typeflag: b'0' file, b'5' dir, b'1' hard link, b'2' symlink.
    /// A member's pax records, by path.
    type Pax<'a> = (&'a str, &'a [(&'a str, &'a [u8])]);
    /// A flattened member: path, typeflag, data or link, pax keys.
    type Seen = (String, u8, String, Vec<String>);

    fn tar(members: &[(&str, u8, &str)], pax: &[Pax<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        for (path, kind, body) in members {
            if let Some((_, records)) = pax.iter().find(|(p, _)| p == path) {
                let records: Vec<(String, Vec<u8>)> = records
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.to_vec()))
                    .collect();
                let bytes = pax_bytes(&records);
                let mut h = [0u8; BLOCK];
                h[..9].copy_from_slice(b"PaxHeader");
                set_octal(&mut h[124..136], bytes.len() as u64);
                h[156] = b'x';
                h[257..263].copy_from_slice(b"ustar\0");
                set_octal(&mut h[100..108], 0o644);
                set_octal(&mut h[108..116], 0);
                set_octal(&mut h[116..124], 0);
                set_octal(&mut h[136..148], 0);
                set_checksum(&mut h);
                out.extend_from_slice(&h);
                out.extend_from_slice(&bytes);
                out.resize(
                    out.len() + (padded(bytes.len() as u64) - bytes.len() as u64) as usize,
                    0,
                );
            }
            let mut h = [0u8; BLOCK];
            h[..path.len()].copy_from_slice(path.as_bytes());
            set_octal(&mut h[100..108], if *kind == b'5' { 0o755 } else { 0o644 });
            set_octal(&mut h[108..116], 0);
            set_octal(&mut h[116..124], 0);
            set_octal(&mut h[136..148], 0);
            h[156] = *kind;
            h[257..263].copy_from_slice(b"ustar\0");
            let data: &[u8] = if *kind == b'0' { body.as_bytes() } else { b"" };
            if matches!(kind, b'1' | b'2') {
                h[157..157 + body.len()].copy_from_slice(body.as_bytes());
            }
            set_octal(&mut h[124..136], data.len() as u64);
            set_checksum(&mut h);
            out.extend_from_slice(&h);
            out.extend_from_slice(data);
            out.resize(
                out.len() + (padded(data.len() as u64) - data.len() as u64) as usize,
                0,
            );
        }
        out.extend_from_slice(&[0u8; 2 * BLOCK]);
        out
    }

    fn streams(layers: &[Vec<u8>]) -> Vec<Box<dyn Read>> {
        layers
            .iter()
            .map(|l| Box::new(io::Cursor::new(l.clone())) as Box<dyn Read>)
            .collect()
    }

    /// The flattened stream, as (path, kind, data or link, pax keys).
    fn flatten(layers: &[Vec<u8>]) -> (Vec<Seen>, Summary) {
        let scratch = std::env::temp_dir().join(format!(
            "enclo-flatten-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&scratch).unwrap();
        let plan = plan(streams(layers)).unwrap();
        let mut out = Vec::new();
        let summary = write(&plan, streams(layers), &mut out, &scratch).unwrap();
        fs::remove_dir_all(&scratch).unwrap();
        let mut members = Members::new(io::Cursor::new(out));
        let mut seen = Vec::new();
        while let Some(m) = members.next().unwrap() {
            let mut data = Vec::new();
            members.copy_data(&mut data).unwrap();
            data.truncate(m.size as usize);
            let body = if m.typeflag() == b'0' {
                String::from_utf8(data).unwrap()
            } else {
                m.link.clone()
            };
            let keys = m.pax.iter().map(|(k, _)| k.clone()).collect();
            seen.push((m.path.clone(), m.typeflag(), body, keys));
        }
        (seen, summary)
    }

    fn paths(seen: &[Seen]) -> Vec<&str> {
        seen.iter().map(|m| m.0.as_str()).collect()
    }

    #[test]
    fn whiteouts_remove_what_the_layers_below_had() {
        let base = tar(
            &[
                ("etc/", b'5', ""),
                ("etc/keep", b'0', "keep"),
                ("etc/gone", b'0', "gone"),
                ("var/cache/", b'5', ""),
                ("var/cache/a", b'0', "a"),
            ],
            &[],
        );
        let top = tar(
            &[("etc/.wh.gone", b'0', ""), ("var/.wh.cache", b'0', "")],
            &[],
        );
        let (seen, summary) = flatten(&[base, top]);
        assert_eq!(paths(&seen), ["etc/", "etc/keep"]);
        assert_eq!(summary.whiteouts, 2);
    }

    #[test]
    fn an_opaque_directory_hides_the_layers_below_and_keeps_its_own() {
        let base = tar(&[("app/", b'5', ""), ("app/old", b'0', "old")], &[]);
        let top = tar(
            &[
                ("app/", b'5', ""),
                ("app/.wh..wh..opq", b'0', ""),
                ("app/new", b'0', "new"),
            ],
            &[],
        );
        let (seen, _) = flatten(&[base, top]);
        assert_eq!(paths(&seen), ["app/", "app/new"]);
    }

    #[test]
    fn a_file_in_place_of_a_directory_takes_its_contents_away() {
        let base = tar(&[("x/", b'5', ""), ("x/inner", b'0', "in")], &[]);
        let top = tar(&[("x", b'0', "now a file")], &[]);
        let (seen, _) = flatten(&[base, top]);
        assert_eq!(seen.len(), 1);
        assert_eq!(
            (seen[0].0.as_str(), seen[0].2.as_str()),
            ("x", "now a file")
        );
    }

    #[test]
    fn a_later_file_replaces_an_earlier_one() {
        let base = tar(&[("f", b'0', "one")], &[]);
        let top = tar(&[("f", b'0', "two")], &[]);
        let (seen, _) = flatten(&[base, top]);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].2, "two");
    }

    #[test]
    fn hard_links_stay_links_unless_their_target_moved_on() {
        let base = tar(
            &[
                ("bin/", b'5', ""),
                ("bin/a", b'0', "busybox"),
                ("bin/b", b'1', "bin/a"),
            ],
            &[],
        );
        // In the same layer: still a link.
        let (seen, summary) = flatten(std::slice::from_ref(&base));
        assert_eq!(seen[2].1, b'1');
        assert_eq!(summary.links_copied, 0);
        // A later layer replaces the target: the link keeps the old data.
        let top = tar(&[("bin/a", b'0', "new")], &[]);
        let (seen, summary) = flatten(&[base.clone(), top]);
        let b = seen.iter().find(|m| m.0 == "bin/b").unwrap();
        assert_eq!((b.1, b.2.as_str()), (b'0', "busybox"));
        assert_eq!(summary.links_copied, 1);
        // A later layer removes the target: the same.
        let top = tar(&[("bin/.wh.a", b'0', "")], &[]);
        let (seen, _) = flatten(&[base, top]);
        assert_eq!(paths(&seen), ["bin/", "bin/b"]);
        assert_eq!(seen[1].2, "busybox");
        // A link to nothing is dropped.
        let broken = tar(&[("c", b'1', "missing")], &[]);
        let (seen, summary) = flatten(&[broken]);
        assert!(seen.is_empty());
        assert_eq!(summary.links_dropped, 1);
    }

    #[test]
    fn xattrs_come_through_and_acls_do_not() {
        let layer = tar(
            &[("usr/bin/ping", b'0', "ping")],
            &[(
                "usr/bin/ping",
                &[
                    (
                        "SCHILY.xattr.security.capability",
                        b"\x01\x00\x00\x02\x00\x20\x00\x00",
                    ),
                    ("SCHILY.xattr.system.posix_acl_access", b"\x02\x00\x00\x00"),
                ],
            )],
        );
        let (seen, summary) = flatten(&[layer]);
        assert_eq!(seen[0].3, ["SCHILY.xattr.security.capability"]);
        assert_eq!(summary.acls_dropped, 1);
    }

    #[test]
    fn long_names_and_paths_with_dot_dot() {
        let long = format!("dir/{}", "n".repeat(150));
        let layer = tar(&[("x", b'0', "x")], &[("x", &[("path", long.as_bytes())])]);
        let (seen, _) = flatten(&[layer]);
        assert_eq!(seen[0].0, long);
        let escape = tar(&[("../evil", b'0', "no")], &[]);
        let (seen, summary) = flatten(&[escape]);
        assert!(seen.is_empty());
        assert_eq!(summary.unsafe_paths, 1);
    }

    #[test]
    fn a_pax_record_length_counts_its_own_digits() {
        for value_len in [0, 1, 5, 6, 7, 90, 95, 96, 994, 995, 996] {
            let records = vec![("k".to_owned(), vec![b'v'; value_len])];
            assert_eq!(parse_pax(&pax_bytes(&records)).unwrap(), records);
        }
    }

    #[test]
    fn layers_are_read_whatever_their_compression() {
        let dir = std::env::temp_dir().join(format!("enclo-layer-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let raw = tar(&[("f", b'0', "data")], &[]);
        let plain = dir.join("plain");
        fs::write(&plain, &raw).unwrap();
        let gz = dir.join("gz");
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&raw).unwrap();
        fs::write(&gz, enc.finish().unwrap()).unwrap();
        let zst = dir.join("zst");
        fs::write(
            &zst,
            ruzstd::encoding::compress_to_vec(
                &raw[..],
                ruzstd::encoding::CompressionLevel::Fastest,
            ),
        )
        .unwrap();
        for path in [&plain, &gz, &zst] {
            let mut back = Vec::new();
            open_layer(path).unwrap().read_to_end(&mut back).unwrap();
            assert_eq!(back, raw);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
