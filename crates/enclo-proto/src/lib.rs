//! The protocol between `enclo-shim` on the host and `enclo-agent` in the guest.
//!
//! One vsock connection carries length-prefixed protobuf frames. Each frame
//! names a stream. Stream zero is control, and each exec gets its own stream.
//!
//! Milestone 0 scope: the message set is the minimum needed to boot, run
//! commands one at a time, and power off. There is no flow control, no stdin,
//! no PTY, and no file transfer yet. The messages are hand-written prost
//! structs so the build needs no `protoc`. A `.proto` file becomes the source
//! of truth once a second language has to speak this.

use std::io::{self, Read, Write};

use prost::Message;

/// Bumped on any change an older peer could not ignore.
pub const PROTOCOL_VERSION: u32 = 1;

/// The vsock port the agent dials. libkrun maps it to a Unix socket on the
/// host, where the shim is already listening.
pub const AGENT_PORT: u32 = 5000;

/// Stream zero carries everything that is not tied to one exec.
pub const CONTROL_STREAM: u32 = 0;

/// Upper bound on one encoded frame. A peer that announces more is broken or
/// hostile, and the connection is closed.
pub const MAX_FRAME_LEN: usize = 1024 * 1024;

/// Upper bound on the payload of one `ExecOutput`, so a frame always fits.
pub const MAX_OUTPUT_CHUNK: usize = 64 * 1024;

/// Capability strings an agent can announce in its hello.
pub mod capability {
    /// Runs one command at a time and relays stdout and stderr.
    pub const EXEC: &str = "exec";
}

#[derive(Clone, PartialEq, Message)]
pub struct Frame {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(oneof = "Body", tags = "10, 11, 12, 13, 20, 21, 22, 30, 31")]
    pub body: Option<Body>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum Body {
    /// agent -> shim, first frame on the connection.
    #[prost(message, tag = "10")]
    Hello(Hello),
    /// shim -> agent, in answer to the hello.
    #[prost(message, tag = "11")]
    Configure(Configure),
    /// agent -> shim, the workload root is mounted and the network is up.
    #[prost(message, tag = "12")]
    Ready(Ready),
    /// agent -> shim, something failed. On the control stream it is fatal.
    #[prost(message, tag = "13")]
    Error(Error),
    /// shim -> agent, start a process on this frame's stream.
    #[prost(message, tag = "20")]
    ExecStart(ExecStart),
    /// agent -> shim, bytes the process wrote.
    #[prost(message, tag = "21")]
    ExecOutput(ExecOutput),
    /// agent -> shim, the process is gone. Last frame on the stream.
    #[prost(message, tag = "22")]
    ExecExit(ExecExit),
    /// shim -> agent, sync, unmount, and stop the guest.
    #[prost(message, tag = "30")]
    Poweroff(Poweroff),
    /// agent -> shim, disks are synced and unmounted. The agent stops the
    /// guest when the shim closes the connection, or after a short wait.
    #[prost(message, tag = "31")]
    Bye(Bye),
}

#[derive(Clone, PartialEq, Message)]
pub struct Hello {
    #[prost(uint32, tag = "1")]
    pub protocol: u32,
    #[prost(string, repeated, tag = "2")]
    pub capabilities: Vec<String>,
    #[prost(string, tag = "3")]
    pub agent_version: String,
    /// Nanoseconds since the guest kernel started when the agent's `main`
    /// began, from `CLOCK_BOOTTIME`.
    #[prost(uint64, tag = "4")]
    pub agent_start_boot_ns: u64,
    /// Same clock, taken just before the hello was written.
    #[prost(uint64, tag = "5")]
    pub hello_boot_ns: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct Configure {
    #[prost(string, tag = "1")]
    pub hostname: String,
    #[prost(message, optional, tag = "2")]
    pub root: Option<RootMount>,
    /// Absent means the guest has no network device.
    #[prost(message, optional, tag = "3")]
    pub network: Option<Network>,
    /// Host wall clock, nanoseconds since the Unix epoch. Zero means leave
    /// the guest clock alone.
    #[prost(uint64, tag = "4")]
    pub clock_unix_ns: u64,
}

/// The two devices that make up the workload root.
#[derive(Clone, PartialEq, Message)]
pub struct RootMount {
    /// Read-only root image, for example `/dev/vdb`.
    #[prost(string, tag = "1")]
    pub lower_device: String,
    #[prost(string, tag = "2")]
    pub lower_fstype: String,
    /// Writable disk, for example `/dev/vdc`.
    #[prost(string, tag = "3")]
    pub upper_device: String,
    #[prost(string, tag = "4")]
    pub upper_fstype: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Network {
    #[prost(string, tag = "1")]
    pub interface: String,
    /// Dotted-quad IPv4 address of the guest.
    #[prost(string, tag = "2")]
    pub address: String,
    #[prost(uint32, tag = "3")]
    pub prefix_len: u32,
    #[prost(string, tag = "4")]
    pub gateway: String,
    #[prost(string, repeated, tag = "5")]
    pub dns: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Ready {
    /// `uname -r` of the guest kernel.
    #[prost(string, tag = "1")]
    pub kernel_release: String,
    /// Filesystem names from `/proc/filesystems`, so the host can record what
    /// the guest kernel supports.
    #[prost(string, repeated, tag = "2")]
    pub filesystems: Vec<String>,
    /// `CLOCK_BOOTTIME` when the configure frame arrived.
    #[prost(uint64, tag = "3")]
    pub configure_boot_ns: u64,
    /// `CLOCK_BOOTTIME` when the overlay root was mounted.
    #[prost(uint64, tag = "4")]
    pub root_mounted_boot_ns: u64,
    /// `CLOCK_BOOTTIME` when the network was configured.
    #[prost(uint64, tag = "5")]
    pub network_up_boot_ns: u64,
    #[prost(uint32, tag = "6")]
    pub pid: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Error {
    #[prost(string, tag = "1")]
    pub message: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ExecStart {
    #[prost(string, repeated, tag = "1")]
    pub argv: Vec<String>,
    /// `KEY=VALUE` entries. The agent adds a default `PATH` if none is given.
    #[prost(string, repeated, tag = "2")]
    pub env: Vec<String>,
    /// Empty means `/`.
    #[prost(string, tag = "3")]
    pub cwd: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ExecOutput {
    /// 1 for stdout, 2 for stderr.
    #[prost(uint32, tag = "1")]
    pub fd: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ExecExit {
    /// Exit code, or 128 plus the signal number if a signal killed it, or
    /// 126/127 if the agent could not start it.
    #[prost(int32, tag = "1")]
    pub code: i32,
    /// Signal number, or zero.
    #[prost(int32, tag = "2")]
    pub signal: i32,
    /// Wall time from spawn to exit, measured in the guest.
    #[prost(uint64, tag = "3")]
    pub duration_ns: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct Poweroff {}

#[derive(Clone, PartialEq, Message)]
pub struct Bye {}

impl Frame {
    pub fn control(body: Body) -> Self {
        Frame {
            stream: CONTROL_STREAM,
            body: Some(body),
        }
    }

    pub fn on(stream: u32, body: Body) -> Self {
        Frame {
            stream,
            body: Some(body),
        }
    }
}

/// Writes one frame: a big-endian `u32` length, then the protobuf bytes.
pub fn write_frame<W: Write>(w: &mut W, frame: &Frame) -> io::Result<()> {
    let len = frame.encoded_len();
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("frame of {len} bytes exceeds the {MAX_FRAME_LEN} byte limit"),
        ));
    }
    let mut buf = Vec::with_capacity(4 + len);
    buf.extend_from_slice(&(len as u32).to_be_bytes());
    frame
        .encode(&mut buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    w.write_all(&buf)
}

/// Reads one frame. Returns `Ok(None)` when the peer closed the connection
/// between frames. A close in the middle of a frame is an error.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<Frame>> {
    let mut len_buf = [0u8; 4];
    let mut filled = 0;
    while filled < len_buf.len() {
        match r.read(&mut len_buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("peer announced a {len} byte frame, limit is {MAX_FRAME_LEN}"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Frame::decode(buf.as_slice())
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(frame: &Frame) -> Frame {
        let mut wire = Vec::new();
        write_frame(&mut wire, frame).unwrap();
        let mut reader = wire.as_slice();
        let back = read_frame(&mut reader).unwrap().unwrap();
        assert!(reader.is_empty(), "read_frame left bytes behind");
        back
    }

    #[test]
    fn frames_roundtrip() {
        let hello = Frame::control(Body::Hello(Hello {
            protocol: PROTOCOL_VERSION,
            capabilities: vec![capability::EXEC.into()],
            agent_version: "0.0.0".into(),
            agent_start_boot_ns: 123,
            hello_boot_ns: 456,
        }));
        assert_eq!(roundtrip(&hello), hello);

        let output = Frame::on(
            7,
            Body::ExecOutput(ExecOutput {
                fd: 2,
                data: vec![0, 255, 10],
            }),
        );
        assert_eq!(roundtrip(&output), output);

        let bye = Frame::control(Body::Bye(Bye {}));
        assert_eq!(roundtrip(&bye), bye);
    }

    #[test]
    fn two_frames_back_to_back() {
        let a = Frame::control(Body::Poweroff(Poweroff {}));
        let b = Frame::on(
            1,
            Body::ExecExit(ExecExit {
                code: 3,
                signal: 0,
                duration_ns: 9,
            }),
        );
        let mut wire = Vec::new();
        write_frame(&mut wire, &a).unwrap();
        write_frame(&mut wire, &b).unwrap();
        let mut reader = wire.as_slice();
        assert_eq!(read_frame(&mut reader).unwrap().unwrap(), a);
        assert_eq!(read_frame(&mut reader).unwrap().unwrap(), b);
        assert_eq!(read_frame(&mut reader).unwrap(), None);
    }

    #[test]
    fn clean_eof_is_none_and_torn_frame_is_an_error() {
        assert_eq!(read_frame(&mut [].as_slice()).unwrap(), None);

        let mut wire = Vec::new();
        write_frame(&mut wire, &Frame::control(Body::Bye(Bye {}))).unwrap();

        let torn_header = &wire[..2];
        let err = read_frame(&mut &torn_header[..]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let torn_body = &wire[..wire.len() - 1];
        let err = read_frame(&mut &torn_body[..]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn oversized_length_is_rejected_before_allocating() {
        let wire = ((MAX_FRAME_LEN + 1) as u32).to_be_bytes();
        let err = read_frame(&mut wire.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn oversized_frame_is_not_written() {
        let frame = Frame::on(
            1,
            Body::ExecOutput(ExecOutput {
                fd: 1,
                data: vec![0; MAX_FRAME_LEN],
            }),
        );
        let mut wire = Vec::new();
        let err = write_frame(&mut wire, &frame).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(wire.is_empty());
    }

    #[test]
    fn garbage_body_is_invalid_data() {
        // Length 3, then bytes that are not a valid protobuf message.
        let wire = [0, 0, 0, 3, 0xff, 0xff, 0xff];
        let err = read_frame(&mut wire.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn largest_output_chunk_fits_in_a_frame() {
        let frame = Frame::on(
            u32::MAX,
            Body::ExecOutput(ExecOutput {
                fd: 2,
                data: vec![0xaa; MAX_OUTPUT_CHUNK],
            }),
        );
        assert!(frame.encoded_len() <= MAX_FRAME_LEN);
    }
}
