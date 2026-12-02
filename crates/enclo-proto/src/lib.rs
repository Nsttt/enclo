//! The protocol between `enclo-shim` on the host and `enclo-agent` in the guest.
//!
//! One vsock connection carries length-prefixed protobuf frames. Each frame
//! names a stream. Stream zero is control, and each exec gets its own stream.
//!
//! The message set covers a boot, commands that run side by side and can be
//! signalled, a byte stream into and out of a command with credit in both
//! directions, a freeze of the writable disk, a clock correction, and a
//! power-off that says whether the disk was unmounted. There is no PTY. The
//! messages are hand-written prost structs so the build needs no `protoc`. A
//! `.proto` file becomes the source of truth once a second language has to
//! speak this.
//!
//! The version stays at 1 for all of that. Each addition is a capability the
//! agent announces in its hello, and the agent sends a new kind of frame only
//! in answer to a new kind of request, so a shim that knows none of them
//! still works with this agent. The tags are fixed: a later change may add
//! tags and must not renumber one.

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

/// The credit one side of a byte stream starts with, and the most it may
/// have outstanding. The agent grants this much for a command's stdin, and
/// the shim names it as `ExecStart::out_window` for a command's stdout.
pub const STREAM_WINDOW: u64 = 1 << 20;

/// Capability strings an agent can announce in its hello.
pub mod capability {
    /// Runs commands and relays stdout and stderr.
    pub const EXEC: &str = "exec";
    /// Runs several commands at once, each on its own stream and in its own
    /// process group, and ends a command when its first process exits.
    pub const EXEC_MULTI: &str = "exec.multi";
    /// Takes `ExecSignal` for a running command.
    pub const EXEC_SIGNAL: &str = "exec.signal";
    /// Takes `ExecStdin` with credit, and honours `ExecStart::out_window`.
    pub const EXEC_STDIN: &str = "exec.stdin";
    /// Honours `Poweroff::grace_ms` and reports in its `Bye` whether the
    /// writable disk was unmounted.
    pub const POWEROFF_GRACE: &str = "poweroff.grace";
    /// Takes `FsFreeze` and `FsThaw`.
    pub const FS_FREEZE: &str = "fs.freeze";
    /// Takes `Clock`.
    pub const CLOCK: &str = "clock";
    /// Runs the `tar-in` and `tar-out` helpers named in `ExecStart::helper`.
    pub const FS_TAR: &str = "fs.tar";
    /// Runs a command as `ExecStart::user`, and as the image's own user
    /// when that is empty, with the image's environment from
    /// `/etc/enclo/env`.
    pub const EXEC_USER: &str = "exec.user";
}

#[derive(Clone, PartialEq, Message)]
pub struct Frame {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(
        oneof = "Body",
        tags = "10, 11, 12, 13, 20, 21, 22, 23, 24, 25, 30, 31, 32, 33, 34, 35"
    )]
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
    /// shim -> agent, on a command's stream: signal its process group.
    #[prost(message, tag = "23")]
    ExecSignal(ExecSignal),
    /// shim -> agent, on a command's stream: bytes for its stdin.
    #[prost(message, tag = "24")]
    ExecStdin(ExecStdin),
    /// Both ways, on a command's stream: credit. From the agent it is room
    /// for more stdin, from the shim it is room for more stdout.
    #[prost(message, tag = "25")]
    ExecWindow(ExecWindow),
    // Tag 26 is reserved.
    /// shim -> agent, end every process, sync, unmount, and stop the guest.
    #[prost(message, tag = "30")]
    Poweroff(Poweroff),
    /// agent -> shim, the workload is gone, and the frame says whether the
    /// writable disk was unmounted. The agent stops the guest when the shim
    /// closes the connection, or after a short wait.
    #[prost(message, tag = "31")]
    Bye(Bye),
    /// shim -> agent, on the control stream: stop writes to the writable
    /// disk so that a copy of it is consistent.
    #[prost(message, tag = "32")]
    FsFreeze(FsFreeze),
    /// shim -> agent, on the control stream: let writes go on.
    #[prost(message, tag = "33")]
    FsThaw(FsThaw),
    /// agent -> shim, the answer to each `FsFreeze` and `FsThaw`.
    #[prost(message, tag = "34")]
    FsState(FsState),
    /// shim -> agent, on the control stream: set the guest's clock. There is
    /// no reply.
    #[prost(message, tag = "35")]
    Clock(Clock),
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
    /// Empty means the home directory of the user it runs as.
    #[prost(string, tag = "3")]
    pub cwd: String,
    /// Give the command a pipe as stdin and feed it with `ExecStdin`. False
    /// means stdin is `/dev/null`.
    #[prost(bool, tag = "4")]
    pub stdin: bool,
    /// Empty for a command in the workload root. Otherwise the name of a
    /// helper built into the agent, `tar-in` or `tar-out`, and `argv` holds
    /// that helper's arguments.
    #[prost(string, tag = "5")]
    pub helper: String,
    /// The credit stdout starts with. The agent then sends no more stdout
    /// than `ExecWindow` frames from the shim allow. Zero means no limit.
    /// Stderr is never limited.
    #[prost(uint64, tag = "6")]
    pub out_window: u64,
    /// Who runs the command: a name in the workload's `/etc/passwd`, or a
    /// number. Empty means the image's own user, the one `/etc/enclo/user`
    /// names, and root when the image names none. A helper ignores it.
    #[prost(string, tag = "7")]
    pub user: String,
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

/// The agent sends this to the command's process group for as long as the
/// command's first process has not been collected, and drops it afterwards.
#[derive(Clone, PartialEq, Message)]
pub struct ExecSignal {
    #[prost(int32, tag = "1")]
    pub signal: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct ExecStdin {
    /// At most `MAX_OUTPUT_CHUNK` bytes, and no more than the agent granted.
    #[prost(bytes = "vec", tag = "1")]
    pub data: Vec<u8>,
    /// Close the command's stdin once `data` is written.
    #[prost(bool, tag = "2")]
    pub eof: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct ExecWindow {
    /// Bytes the receiver may send on top of what it was granted before.
    #[prost(uint64, tag = "1")]
    pub bytes: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct Poweroff {
    /// How long processes get between SIGTERM and SIGKILL. Zero means
    /// SIGKILL at once, which is also what a shim from 0.1.0 asks for.
    #[prost(uint32, tag = "1")]
    pub grace_ms: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Bye {
    /// The writable disk was unmounted, or made read-only when it could not
    /// be. False means its journal has work to replay at the next mount.
    #[prost(bool, tag = "1")]
    pub clean: bool,
    /// What went wrong on the way down, or empty.
    #[prost(string, tag = "2")]
    pub detail: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct FsFreeze {
    /// The agent thaws by itself after this long, so a shim that dies while
    /// it holds a freeze cannot leave the guest stuck.
    #[prost(uint32, tag = "1")]
    pub timeout_ms: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct FsThaw {}

#[derive(Clone, PartialEq, Message)]
pub struct FsState {
    /// Whether the disk is frozen now.
    #[prost(bool, tag = "1")]
    pub frozen: bool,
    /// In answer to a thaw: the agent had already thawed at the freeze's
    /// timeout, so a copy taken meanwhile is not to be trusted.
    #[prost(bool, tag = "2")]
    pub auto_thawed: bool,
    /// Why the request failed, or empty.
    #[prost(string, tag = "3")]
    pub error: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Clock {
    /// Host wall clock, nanoseconds since the Unix epoch.
    #[prost(uint64, tag = "1")]
    pub unix_ns: u64,
}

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

        let bye = Frame::control(Body::Bye(Bye::default()));
        assert_eq!(roundtrip(&bye), bye);
    }

    #[test]
    fn every_addition_roundtrips() {
        let frames = [
            Frame::on(
                3,
                Body::ExecStart(ExecStart {
                    argv: vec!["/root".into()],
                    env: vec!["A=b".into()],
                    cwd: "/tmp".into(),
                    user: String::new(),
                    stdin: true,
                    helper: "tar-in".into(),
                    out_window: STREAM_WINDOW,
                }),
            ),
            Frame::on(3, Body::ExecSignal(ExecSignal { signal: 15 })),
            Frame::on(
                3,
                Body::ExecStdin(ExecStdin {
                    data: vec![0, 255, 10],
                    eof: true,
                }),
            ),
            Frame::on(3, Body::ExecWindow(ExecWindow { bytes: u64::MAX })),
            Frame::control(Body::Poweroff(Poweroff { grace_ms: 5000 })),
            Frame::control(Body::Bye(Bye {
                clean: true,
                detail: "umount /run/enclo/rw: busy".into(),
            })),
            Frame::control(Body::FsFreeze(FsFreeze {
                timeout_ms: 120_000,
            })),
            Frame::control(Body::FsThaw(FsThaw {})),
            Frame::control(Body::FsState(FsState {
                frozen: true,
                auto_thawed: true,
                error: "no".into(),
            })),
            Frame::control(Body::Clock(Clock {
                unix_ns: 1_800_000_000_000_000_000,
            })),
        ];
        for frame in frames {
            assert_eq!(roundtrip(&frame), frame);
        }
    }

    /// The frame set of 0.1.0, redeclared, so the tests below can speak as
    /// a shim or an agent of that version does.
    mod v010 {
        use prost::Message;

        #[derive(Clone, PartialEq, Message)]
        pub struct Frame {
            #[prost(uint32, tag = "1")]
            pub stream: u32,
            #[prost(oneof = "Body", tags = "20, 30, 31")]
            pub body: Option<Body>,
        }

        #[derive(Clone, PartialEq, prost::Oneof)]
        pub enum Body {
            #[prost(message, tag = "20")]
            ExecStart(ExecStart),
            #[prost(message, tag = "30")]
            Poweroff(Poweroff),
            #[prost(message, tag = "31")]
            Bye(Bye),
        }

        #[derive(Clone, PartialEq, Message)]
        pub struct ExecStart {
            #[prost(string, repeated, tag = "1")]
            pub argv: Vec<String>,
            #[prost(string, repeated, tag = "2")]
            pub env: Vec<String>,
            #[prost(string, tag = "3")]
            pub cwd: String,
        }

        #[derive(Clone, PartialEq, Message)]
        pub struct Poweroff {}

        #[derive(Clone, PartialEq, Message)]
        pub struct Bye {}
    }

    #[test]
    fn frames_of_the_old_version_decode_with_defaults() {
        let old = [
            v010::Frame {
                stream: 0,
                body: Some(v010::Body::Poweroff(v010::Poweroff {})),
            },
            v010::Frame {
                stream: 0,
                body: Some(v010::Body::Bye(v010::Bye {})),
            },
            v010::Frame {
                stream: 4,
                body: Some(v010::Body::ExecStart(v010::ExecStart {
                    argv: vec!["true".into()],
                    env: Vec::new(),
                    cwd: "/".into(),
                })),
            },
        ];
        let new: Vec<Frame> = old
            .iter()
            .map(|frame| Frame::decode(frame.encode_to_vec().as_slice()).unwrap())
            .collect();
        // No grace: an old shim gets the SIGKILL at once that it always got.
        assert_eq!(
            new[0],
            Frame::control(Body::Poweroff(Poweroff { grace_ms: 0 }))
        );
        assert_eq!(
            new[1],
            Frame::control(Body::Bye(Bye {
                clean: false,
                detail: String::new(),
            }))
        );
        assert_eq!(
            new[2],
            Frame::on(
                4,
                Body::ExecStart(ExecStart {
                    argv: vec!["true".into()],
                    env: Vec::new(),
                    cwd: "/".into(),
                    user: String::new(),
                    stdin: false,
                    helper: String::new(),
                    out_window: 0,
                }),
            )
        );
    }

    #[test]
    fn the_old_version_reads_new_frames_and_drops_what_it_does_not_know() {
        let decode = |frame: &Frame| v010::Frame::decode(frame.encode_to_vec().as_slice()).unwrap();

        let poweroff = decode(&Frame::control(Body::Poweroff(Poweroff { grace_ms: 5000 })));
        assert_eq!(poweroff.body, Some(v010::Body::Poweroff(v010::Poweroff {})));
        let bye = decode(&Frame::control(Body::Bye(Bye {
            clean: true,
            detail: "all unmounted".into(),
        })));
        assert_eq!(bye.body, Some(v010::Body::Bye(v010::Bye {})));
        let start = decode(&Frame::on(
            2,
            Body::ExecStart(ExecStart {
                argv: vec!["true".into()],
                env: Vec::new(),
                cwd: String::new(),
                user: String::new(),
                stdin: true,
                helper: "tar-out".into(),
                out_window: 9,
            }),
        ));
        assert_eq!(
            start.body,
            Some(v010::Body::ExecStart(v010::ExecStart {
                argv: vec!["true".into()],
                env: Vec::new(),
                cwd: String::new(),
            }))
        );

        // A body the old version has no tag for is a frame with no body,
        // which it logs and ignores. The stream number still comes through.
        let signal = decode(&Frame::on(2, Body::ExecSignal(ExecSignal { signal: 9 })));
        assert_eq!((signal.stream, signal.body), (2, None));
    }

    #[test]
    fn an_unknown_tag_still_decodes_to_no_body() {
        // Field 1 is the stream. Field 26, the reserved tag, and field 99
        // each hold an empty message. Neither is a body this version knows.
        for tag in [26u32, 99] {
            let mut wire = vec![0x08, 0x05];
            prost::encoding::encode_key(tag, prost::encoding::WireType::LengthDelimited, &mut wire);
            wire.push(0);
            let frame = Frame::decode(wire.as_slice()).unwrap();
            assert_eq!((frame.stream, frame.body), (5, None), "tag {tag}");
        }
    }

    #[test]
    fn the_tags_are_the_ones_the_protocol_fixed() {
        // The first byte after the stream field is the key of the body: the
        // tag shifted left by three, with wire type 2. A tag over 15 takes a
        // second byte. Renumbering a body would break every installed guest
        // image, so each tag is pinned here.
        let tag_of = |body: Body| {
            let wire = Frame::on(1, body).encode_to_vec();
            let mut rest = &wire[2..];
            prost::encoding::decode_key(&mut rest).unwrap().0
        };
        assert_eq!(tag_of(Body::Hello(Hello::default())), 10);
        assert_eq!(tag_of(Body::Configure(Configure::default())), 11);
        assert_eq!(tag_of(Body::Ready(Ready::default())), 12);
        assert_eq!(tag_of(Body::Error(Error::default())), 13);
        assert_eq!(tag_of(Body::ExecStart(ExecStart::default())), 20);
        assert_eq!(tag_of(Body::ExecOutput(ExecOutput::default())), 21);
        assert_eq!(tag_of(Body::ExecExit(ExecExit::default())), 22);
        assert_eq!(tag_of(Body::ExecSignal(ExecSignal::default())), 23);
        assert_eq!(tag_of(Body::ExecStdin(ExecStdin::default())), 24);
        assert_eq!(tag_of(Body::ExecWindow(ExecWindow::default())), 25);
        assert_eq!(tag_of(Body::Poweroff(Poweroff::default())), 30);
        assert_eq!(tag_of(Body::Bye(Bye::default())), 31);
        assert_eq!(tag_of(Body::FsFreeze(FsFreeze::default())), 32);
        assert_eq!(tag_of(Body::FsThaw(FsThaw::default())), 33);
        assert_eq!(tag_of(Body::FsState(FsState::default())), 34);
        assert_eq!(tag_of(Body::Clock(Clock::default())), 35);
    }

    #[test]
    fn two_frames_back_to_back() {
        let a = Frame::control(Body::Poweroff(Poweroff::default()));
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
        write_frame(&mut wire, &Frame::control(Body::Bye(Bye::default()))).unwrap();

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
