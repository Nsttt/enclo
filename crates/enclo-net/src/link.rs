//! The shim's end of the socket pair that backs the guest's virtio-net device.
//!
//! libkrun speaks the framing passt uses on a Unix stream socket: each
//! Ethernet frame is prefixed with its length as a big-endian `u32`. This
//! module turns that byte stream into frames for smoltcp and back.

use enclo_sys::UnixStream;
use std::collections::VecDeque;
use std::io::{self, Read, Write};

use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::time::Instant;

/// Ethernet header plus a 1500 byte payload. No offloads are negotiated, so
/// the guest never sends more.
pub const MAX_FRAME_LEN: usize = 1514;
const MIN_FRAME_LEN: usize = 14;
const HEADER_LEN: usize = 4;

/// Frames queued for smoltcp before reading from the guest pauses.
const RX_QUEUE_FRAMES: usize = 2048;
/// Bytes queued for the guest before smoltcp is told to hold its segments.
const TX_QUEUE_BYTES: usize = 4 * 1024 * 1024;
const READ_CHUNK: usize = 256 * 1024;

/// Splits the guest's byte stream into frames.
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    /// Start of the first unconsumed byte in `buf`.
    start: usize,
}

impl FrameDecoder {
    pub fn push(&mut self, bytes: &[u8]) {
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        } else if self.start > READ_CHUNK {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete frame, `None` if more bytes are needed, or an error
    /// if the stream cannot be a sequence of Ethernet frames. After an error
    /// the stream is out of sync and the link must be dropped.
    pub fn next_frame(&mut self) -> io::Result<Option<&[u8]>> {
        let pending = &self.buf[self.start..];
        let Some(header) = pending.first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*header) as usize;
        if !(MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("guest sent a {len} byte frame"),
            ));
        }
        if pending.len() < HEADER_LEN + len {
            return Ok(None);
        }
        let begin = self.start + HEADER_LEN;
        self.start = begin + len;
        Ok(Some(&self.buf[begin..begin + len]))
    }
}

pub struct VmLink {
    socket: UnixStream,
    decoder: FrameDecoder,
    /// Scratch space for one read from the socket.
    chunk: Vec<u8>,
    /// Frames from the guest that smoltcp has not processed yet.
    rx: VecDeque<Vec<u8>>,
    /// Framed bytes for the guest, starting at `tx_written`.
    tx: Vec<u8>,
    tx_written: usize,
    pub frames_from_guest: u64,
    pub frames_to_guest: u64,
    pub bytes_from_guest: u64,
    pub bytes_to_guest: u64,
}

impl VmLink {
    pub fn new(socket: UnixStream) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(VmLink {
            socket,
            decoder: FrameDecoder::default(),
            chunk: vec![0; READ_CHUNK],
            rx: VecDeque::new(),
            tx: Vec::new(),
            tx_written: 0,
            frames_from_guest: 0,
            frames_to_guest: 0,
            bytes_from_guest: 0,
            bytes_to_guest: 0,
        })
    }

    pub fn socket(&self) -> &UnixStream {
        &self.socket
    }

    /// Whether reading should continue. False while smoltcp has a full queue.
    pub fn wants_read(&self) -> bool {
        self.rx.len() < RX_QUEUE_FRAMES
    }

    /// Whether bytes for the guest are waiting on a full socket.
    pub fn wants_write(&self) -> bool {
        self.tx_written < self.tx.len()
    }

    /// Whether the queue towards the guest has reached its budget.
    fn tx_full(&self) -> bool {
        self.tx.len() - self.tx_written >= TX_QUEUE_BYTES
    }

    /// Whether a poll of the interface would make progress on frames that
    /// were read from the guest earlier and held back.
    pub fn has_frames_it_can_process(&self) -> bool {
        !self.rx.is_empty() && !self.tx_full()
    }

    /// Reads what the guest has sent and queues the frames. `on_frame` sees
    /// each one first. Returns `false` when the guest's end has closed.
    pub fn read_frames(&mut self, mut on_frame: impl FnMut(&[u8])) -> io::Result<bool> {
        while self.wants_read() {
            match self.socket.read(&mut self.chunk) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.decoder.push(&self.chunk[..n]);
                    while let Some(frame) = self.decoder.next_frame()? {
                        on_frame(frame);
                        self.frames_from_guest += 1;
                        self.bytes_from_guest += frame.len() as u64;
                        self.rx.push_back(frame.to_vec());
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// Writes as much queued data to the guest as the socket takes.
    pub fn flush(&mut self) -> io::Result<()> {
        let result = loop {
            if !self.wants_write() {
                break Ok(());
            }
            // At most a chunk at a time. Windows takes a non-blocking write
            // whole when its socket buffer has any room at all, so one
            // write of the whole queue would never block there.
            let end = self.tx.len().min(self.tx_written + READ_CHUNK);
            match self.socket.write(&self.tx[self.tx_written..end]) {
                Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => self.tx_written += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        };
        // Give back what was written, whether or not the queue emptied. A
        // guest that reads slower than it is sent to never lets it empty, and
        // the buffer would otherwise grow with everything ever sent.
        self.tx.drain(..self.tx_written);
        self.tx_written = 0;
        result
    }
}

pub struct RxToken {
    frame: Vec<u8>,
}

impl phy::RxToken for RxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.frame)
    }
}

pub struct TxToken<'a> {
    tx: &'a mut Vec<u8>,
    frames: &'a mut u64,
    bytes: &'a mut u64,
}

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let start = self.tx.len();
        self.tx.extend_from_slice(&(len as u32).to_be_bytes());
        self.tx.resize(start + HEADER_LEN + len, 0);
        *self.frames += 1;
        *self.bytes += len as u64;
        f(&mut self.tx[start + HEADER_LEN..])
    }
}

impl Device for VmLink {
    type RxToken<'a> = RxToken;
    type TxToken<'a> = TxToken<'a>;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        // smoltcp answers some frames on the spot, such as ARP requests and
        // connection attempts it resets. Those answers go through the token
        // handed out here, so the budget has to hold here too. Otherwise a
        // guest that sends without reading could grow the queue forever.
        // Frames left in `rx` stop further reads once it fills, and that
        // pushes back on the guest.
        if self.tx_full() {
            return None;
        }
        let frame = self.rx.pop_front()?;
        Some((
            RxToken { frame },
            TxToken {
                tx: &mut self.tx,
                frames: &mut self.frames_to_guest,
                bytes: &mut self.bytes_to_guest,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        // Returning None makes smoltcp keep its data and retry on a later
        // poll, which is how a slow guest pushes back on a fast server.
        if self.tx_full() {
            return None;
        }
        Some(TxToken {
            tx: &mut self.tx,
            frames: &mut self.frames_to_guest,
            bytes: &mut self.bytes_to_guest,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = MAX_FRAME_LEN;
        caps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(payload: &[u8]) -> Vec<u8> {
        let mut out = (payload.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn decodes_frames_split_across_reads() {
        let a = vec![0xaa; 60];
        let b = vec![0xbb; MAX_FRAME_LEN];
        let mut wire = framed(&a);
        wire.extend(framed(&b));

        let mut decoder = FrameDecoder::default();
        let mut frames = Vec::new();
        // Feed it in awkward pieces, including a split inside the header.
        for piece in wire.chunks(7) {
            decoder.push(piece);
            while let Some(frame) = decoder.next_frame().unwrap() {
                frames.push(frame.to_vec());
            }
        }
        assert_eq!(frames, vec![a, b]);
    }

    #[test]
    fn decodes_several_frames_from_one_read() {
        let mut wire = Vec::new();
        for byte in 0..5u8 {
            wire.extend(framed(&[byte; 64]));
        }
        let mut decoder = FrameDecoder::default();
        decoder.push(&wire);
        for byte in 0..5u8 {
            assert_eq!(decoder.next_frame().unwrap().unwrap(), &[byte; 64][..]);
        }
        assert!(decoder.next_frame().unwrap().is_none());
    }

    #[test]
    fn rejects_lengths_that_cannot_be_ethernet() {
        for len in [0u32, 13, MAX_FRAME_LEN as u32 + 1, u32::MAX] {
            let mut decoder = FrameDecoder::default();
            decoder.push(&len.to_be_bytes());
            let err = decoder.next_frame().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "length {len}");
        }
    }

    fn queue_frame(link: &mut VmLink) -> bool {
        match link.transmit(Instant::from_micros(0)) {
            Some(token) => {
                phy::TxToken::consume(token, MAX_FRAME_LEN, |frame| frame.fill(0x77));
                true
            }
            None => false,
        }
    }

    #[test]
    fn replies_wait_while_the_guest_is_not_reading() {
        let (ours, _guest) = UnixStream::pair().unwrap();
        let mut link = VmLink::new(ours).unwrap();

        // The queue towards the guest is at its budget.
        while queue_frame(&mut link) {}

        // A frame that would be answered at once, such as an ARP request,
        // must stay queued. Answering it would grow the transmit queue past
        // its budget, as often as the guest cares to ask.
        link.rx.push_back(vec![0; 60]);
        assert!(link.receive(Instant::from_micros(0)).is_none());
        assert_eq!(link.rx.len(), 1, "the frame must wait, not vanish");
        assert!(!link.has_frames_it_can_process());

        // The socket takes part of the queue, which makes room for a reply.
        link.flush().unwrap();
        assert!(link.wants_write(), "the socket cannot have taken it all");
        assert!(link.has_frames_it_can_process());
        assert!(link.receive(Instant::from_micros(0)).is_some());
    }

    #[test]
    fn a_blocked_flush_gives_back_the_bytes_it_wrote() {
        let (ours, mut guest) = UnixStream::pair().unwrap();
        let mut link = VmLink::new(ours).unwrap();
        let limit = TX_QUEUE_BYTES + MAX_FRAME_LEN + HEADER_LEN;

        // A guest that reads slower than frames arrive, for a long time. The
        // queue never empties, so memory for bytes already written has to be
        // reclaimed along the way or it grows with the size of the transfer.
        let mut scratch = [0u8; 4096];
        for round in 0..4000 {
            for _ in 0..8 {
                queue_frame(&mut link);
            }
            link.flush().unwrap();
            assert!(
                link.tx.len() <= limit,
                "round {round}: {} bytes",
                link.tx.len()
            );
            if link.wants_write() {
                assert_eq!(link.tx_written, 0, "round {round}");
            }
            guest.read_exact(&mut scratch).unwrap();
        }
    }

    #[test]
    fn buffer_does_not_grow_without_bound() {
        let mut decoder = FrameDecoder::default();
        let wire = framed(&[0x55; 1000]);
        for _ in 0..10_000 {
            decoder.push(&wire);
            assert!(decoder.next_frame().unwrap().is_some());
        }
        assert!(decoder.buf.capacity() < 4 * READ_CHUNK);
    }
}
