//! The control socket of a running sandbox, and the files its supervisor
//! leaves beside it.
//!
//! A sandbox that is up has one supervisor, `enclo-shim serve`, and that
//! process listens on `run/ctl.sock` in the sandbox's directory. Everything
//! that wants something of the VM asks there: the `enclo` command, its MCP
//! server, and `enclo-shim ctl` for a person debugging. This crate is what
//! both ends agree on, so it holds no I/O beyond reading and writing frames
//! on a stream it is given.
//!
//! A connection carries one operation. The client's first frame is the
//! request and the server's first frame is the reply. Events may follow,
//! and either side may close. Frames are a big-endian `u32` length, which
//! counts the kind byte and the payload, then the kind byte, then the
//! payload. Kind `J` is one JSON object. Kind `D` is one channel byte and up
//! to [`DATA_CHUNK`] raw bytes, the way a stream's stdin and stdout travel.
//!
//! The `status` and `shutdown` requests and the `ok`, `code` and `message`
//! fields of every reply are frozen: a later version may add fields and
//! must not change these. That is what lets a new `enclo` stop a VM that
//! an old supervisor started.

/// The guest's signal numbers, Linux's, which are what every signal field
/// carries whatever the host is. On Windows the host has none of its own.
pub mod signal {
    pub const HUP: i32 = 1;
    pub const INT: i32 = 2;
    pub const KILL: i32 = 9;
    pub const TERM: i32 = 15;
    pub const CONT: i32 = 18;
}

use std::fmt;
use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// The version of the requests and replies on the control socket. A request
/// names the one it speaks in its `v` field.
pub const CTL_PROTOCOL: u32 = 1;

/// The largest frame either side sends, kind byte included. A larger length
/// is refused before any of the frame is read.
pub const MAX_FRAME: usize = 1 << 20;

/// The most raw bytes one data frame carries.
pub const DATA_CHUNK: usize = 65536;

/// The kind byte of a JSON frame.
pub const KIND_JSON: u8 = b'J';
/// The kind byte of a data frame.
pub const KIND_DATA: u8 = b'D';

/// The channel of a data frame that carries a stream's stdin, client to
/// server. An empty one is the end of stdin.
pub const CHANNEL_STDIN: u8 = 0;
/// The channel of a data frame that carries a stream's stdout, server to
/// client.
pub const CHANNEL_STDOUT: u8 = 1;

/// What `enclo exec` and the records give for a command that timed out.
pub const EXIT_TIMED_OUT: i32 = 124;
/// What they give when enclo failed, or the sandbox went down under the
/// command.
pub const EXIT_FAILED: i32 = 125;

/// The longest time a command or a stream may be given, in seconds: a day,
/// the CLI's own bound. The supervisor refuses more, and refuses zero, since
/// a request may come from any client and a deadline must be one it can
/// count to.
pub const MAX_TIMEOUT_SECS: u64 = 24 * 60 * 60;

/// The names of the files a sandbox's supervisor reads and writes.
pub mod files {
    /// In the run directory: the control socket.
    pub const CTL_SOCKET: &str = "ctl.sock";
    /// In the run directory: what the VM is doing, while it is up.
    pub const VM_STATE: &str = "vm.json";
    /// In the run directory: how the last VM ended.
    pub const LAST_SHUTDOWN: &str = "last.json";
    /// In the run directory: the spec the supervisor was started with.
    pub const SPEC: &str = "spec.json";
    /// In the run directory: what the supervisor and the VM process said.
    pub const SHIM_LOG: &str = "shim.log";
    /// In the run directory: what confines the VM process, and which
    /// libraries it runs. Written by the VM process once it is confined.
    pub const CONFINEMENT: &str = "confinement.json";
    /// In an exec's directory: what was asked, without the environment.
    pub const REQUEST: &str = "request.json";
    /// In an exec's directory: how it ended. Written once, by a rename.
    pub const RESULT: &str = "result.json";
    /// In an exec's directory: its output.
    pub const STDOUT: &str = "stdout";
    pub const STDERR: &str = "stderr";
}

/// One frame as read off the socket.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Json(Value),
    Data {
        channel: u8,
        bytes: Vec<u8>,
    },
    /// The peer closed the connection between frames.
    Eof,
}

/// Writes one JSON frame. The value must serialize to an object.
pub fn write_json<W: Write>(w: &mut W, value: &impl Serialize) -> io::Result<()> {
    let text = serde_json::to_vec(value).map_err(io::Error::other)?;
    if !text.starts_with(b"{") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a JSON frame holds one object",
        ));
    }
    write_frame(w, KIND_JSON, &[&text])
}

/// Writes one data frame on `channel`.
pub fn write_data<W: Write>(w: &mut W, channel: u8, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > DATA_CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("a data frame holds at most {DATA_CHUNK} bytes"),
        ));
    }
    write_frame(w, KIND_DATA, &[&[channel], bytes])
}

fn write_frame<W: Write>(w: &mut W, kind: u8, parts: &[&[u8]]) -> io::Result<()> {
    let len = 1 + parts.iter().map(|p| p.len()).sum::<usize>();
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("a {len} byte frame is over the limit of {MAX_FRAME}"),
        ));
    }
    // One buffer and one write, so a frame never goes out in pieces that a
    // second writer could get between.
    let mut wire = Vec::with_capacity(4 + len);
    wire.extend_from_slice(&(len as u32).to_be_bytes());
    wire.push(kind);
    for part in parts {
        wire.extend_from_slice(part);
    }
    w.write_all(&wire)?;
    w.flush()
}

/// Reads one frame. A close between frames is [`Frame::Eof`]. A close in
/// the middle of one, a length over [`MAX_FRAME`], an unknown kind and a
/// JSON frame that is not one object are errors, and the connection is of
/// no further use after any of them.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Frame> {
    let mut prefix = [0u8; 4];
    let mut got = 0;
    while got < prefix.len() {
        match r.read(&mut prefix[got..]) {
            Ok(0) if got == 0 => return Ok(Frame::Eof),
            Ok(0) => return Err(torn()),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_be_bytes(prefix) as usize;
    if len == 0 {
        return Err(invalid("an empty frame has no kind"));
    }
    if len > MAX_FRAME {
        return Err(invalid(&format!(
            "the peer announced a {len} byte frame, and the limit is {MAX_FRAME}"
        )));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            torn()
        } else {
            e
        }
    })?;
    match body[0] {
        KIND_JSON => {
            let value: Value = serde_json::from_slice(&body[1..])
                .map_err(|e| invalid(&format!("a JSON frame that does not parse: {e}")))?;
            if !value.is_object() {
                return Err(invalid("a JSON frame that is not one object"));
            }
            Ok(Frame::Json(value))
        }
        KIND_DATA => {
            let Some((&channel, bytes)) = body[1..].split_first() else {
                return Err(invalid("a data frame without its channel"));
            };
            if bytes.len() > DATA_CHUNK {
                return Err(invalid("a data frame over the chunk size"));
            }
            Ok(Frame::Data {
                channel,
                bytes: bytes.to_vec(),
            })
        }
        other => Err(invalid(&format!("a frame of unknown kind {other:#04x}"))),
    }
}

fn torn() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the connection closed in the middle of a frame",
    )
}

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

/// What went wrong, as a word a program can act on. The CLI prints it as
/// `error_code`, and the control socket puts it in every refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    /// Something else holds what was asked for. Often worth a retry.
    Conflict,
    /// The other side is too old or too new for this, or cannot do it.
    NotSupported,
    /// Too many commands, or too many connections, at once.
    QuotaExceeded,
    /// Too little room on the host, or in the sandbox.
    InsufficientStorage,
    /// The runtime files are missing.
    ImageNotFound,
    NotFound,
    InvalidArgument,
    /// The VM did not boot, went down under the operation, or its agent
    /// stopped answering.
    Unavailable,
    /// An archive member was refused.
    UnsafePath,
    Internal,
    /// The host has no room for the sandbox: too few vCPUs or too little
    /// memory left.
    HostFull,
    /// A network policy this caller may not give a sandbox, such as `open`
    /// when the config does not enable it.
    PolicyDenied,
}

impl Code {
    pub const ALL: [Code; 12] = [
        Code::Conflict,
        Code::NotSupported,
        Code::QuotaExceeded,
        Code::InsufficientStorage,
        Code::ImageNotFound,
        Code::NotFound,
        Code::InvalidArgument,
        Code::Unavailable,
        Code::UnsafePath,
        Code::Internal,
        Code::HostFull,
        Code::PolicyDenied,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Code::Conflict => "conflict",
            Code::NotSupported => "not_supported",
            Code::QuotaExceeded => "quota_exceeded",
            Code::InsufficientStorage => "insufficient_storage",
            Code::ImageNotFound => "image_not_found",
            Code::NotFound => "not_found",
            Code::InvalidArgument => "invalid_argument",
            Code::Unavailable => "unavailable",
            Code::UnsafePath => "unsafe_path",
            Code::Internal => "internal",
            Code::HostFull => "host_full",
            Code::PolicyDenied => "policy_denied",
        }
    }

    pub fn parse(text: &str) -> Option<Code> {
        Code::ALL.into_iter().find(|code| code.as_str() == text)
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A request as it travels: the version beside the operation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub v: u32,
    #[serde(flatten)]
    pub request: Request,
}

impl Envelope {
    pub fn new(request: Request) -> Envelope {
        Envelope {
            v: CTL_PROTOCOL,
            request,
        }
    }
}

/// The operations, named by `op`. Unknown fields are ignored, so a newer
/// client can add some.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// What the VM is doing. Answered in every phase, and never counts as
    /// activity.
    Status {},
    /// Runs commands, in order, as one job.
    Exec(ExecRequest),
    /// Whether an exec is still running, and with `block` its exit event.
    Wait {
        exec: u64,
        #[serde(default)]
        block: bool,
    },
    /// Ends one running exec, or all of them.
    Kill(KillRequest),
    /// Runs one command with its stdin and stdout on this connection.
    Stream(StreamRequest),
    /// Freezes the writable disk for as long as this connection holds it.
    Freeze { timeout_ms: u64 },
    /// Sent on a freeze's connection: lets writes go on.
    Thaw {},
    /// Powers the VM off. Replied to at the very end.
    Shutdown(ShutdownRequest),
    /// Sets when the VM stops for good, in Unix seconds, or with `None`
    /// that it never does. A supervisor older than this request refuses it,
    /// and the daemon then stops the sandbox at the deadline itself.
    Deadline { expires_at_unix: Option<u64> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecRequest {
    pub commands: Vec<Command>,
    #[serde(default)]
    pub stop_on_failure: bool,
    /// The most bytes kept of each of a command's two output streams.
    #[serde(default)]
    pub output_limit_bytes: Option<u64>,
    /// Between SIGTERM and SIGKILL when a command's time is up. Absent
    /// means the supervisor's own.
    #[serde(default)]
    pub kill_grace_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Command {
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    /// Who runs it, as `ExecStart::user` says. Empty for the image's own
    /// user. A supervisor older than this field runs it as root.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_timeout_secs() -> u64 {
    120
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KillRequest {
    /// Absent or null: every running command.
    #[serde(default)]
    pub exec: Option<u64>,
    #[serde(default = "default_signal")]
    pub signal: i32,
    #[serde(default = "default_grace_ms")]
    pub grace_ms: u64,
}

fn default_signal() -> i32 {
    15
}

fn default_grace_ms() -> u64 {
    5000
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamRequest {
    /// `tar-in` or `tar-out`, with `args` as the helper's arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// A command of its own. Exactly one of `helper` and `argv` is given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShutdownRequest {
    #[serde(default = "default_grace_ms_u32")]
    pub grace_ms: u32,
    /// One of the reasons a client may give: stop, remove, run, upgrade.
    #[serde(default)]
    pub reason: Option<Reason>,
    /// Shut down only when no command runs. Otherwise the request is
    /// refused with `conflict`, and nothing changes. The supervisor decides
    /// under the same lock that admits commands, so none can slip in
    /// between the look and the shutdown.
    #[serde(default, skip_serializing_if = "is_false")]
    pub if_idle: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn default_grace_ms_u32() -> u32 {
    5000
}

/// A refusal: `{"ok":false,"code":..,"message":..,"retry":..}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub code: Code,
    pub message: String,
    /// Whether the same request may work if sent again in a moment.
    #[serde(default)]
    pub retry: bool,
    /// For `not_supported` on a version: the lowest and highest the
    /// server speaks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported: Option<[u32; 2]>,
}

impl Failure {
    pub fn new(code: Code, message: impl Into<String>) -> Failure {
        Failure {
            code,
            message: message.into(),
            retry: false,
            supported: None,
        }
    }

    /// The same refusal, marked as worth a retry.
    pub fn retry(mut self) -> Failure {
        self.retry = true;
        self
    }

    /// The reply frame for it.
    pub fn reply(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        if let Some(object) = value.as_object_mut() {
            object.insert("ok".to_owned(), Value::Bool(false));
        }
        value
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// The reply frame for a success: `body`'s fields with `"ok": true`.
pub fn ok_reply(body: &impl Serialize) -> Value {
    let mut object = match serde_json::to_value(body) {
        Ok(Value::Object(object)) => object,
        _ => Map::new(),
    };
    object.insert("ok".to_owned(), Value::Bool(true));
    Value::Object(object)
}

/// Reads a reply frame: the body of a success, or the refusal.
pub fn parse_reply<T: DeserializeOwned>(reply: Value) -> Result<T, Failure> {
    if reply.get("ok") == Some(&Value::Bool(true)) {
        return serde_json::from_value(reply).map_err(|e| {
            Failure::new(
                Code::Internal,
                format!("the supervisor's reply does not parse: {e}"),
            )
        });
    }
    match serde_json::from_value::<Failure>(reply.clone()) {
        Ok(failure) => Err(failure),
        // A refusal whose code this build does not know keeps its message.
        Err(_) => Err(Failure::new(
            Code::Internal,
            reply["message"]
                .as_str()
                .unwrap_or("the supervisor refused the request")
                .to_owned(),
        )),
    }
}

/// Reads a request frame on the server's side. A version this build does
/// not speak is refused before the operation is looked at, so a newer
/// client learns which versions it may use.
pub fn parse_request(value: Value) -> Result<Request, Failure> {
    match value.get("v").and_then(Value::as_u64) {
        Some(v) if v == u64::from(CTL_PROTOCOL) => {}
        Some(v) => {
            let mut failure = Failure::new(
                Code::NotSupported,
                format!(
                    "this supervisor speaks version {CTL_PROTOCOL} of the control protocol, \
                     not {v}"
                ),
            );
            failure.supported = Some([CTL_PROTOCOL, CTL_PROTOCOL]);
            return Err(failure);
        }
        None => {
            return Err(Failure::new(
                Code::InvalidArgument,
                "a request names its version in \"v\"",
            ));
        }
    }
    serde_json::from_value::<Envelope>(value)
        .map(|envelope| envelope.request)
        .map_err(|e| {
            Failure::new(
                Code::InvalidArgument,
                format!("a request that does not parse: {e}"),
            )
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmPhase {
    Booting,
    Running,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecKind {
    Exec,
    Stream,
}

/// One running exec, as `status` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunningExec {
    pub exec: u64,
    pub kind: ExecKind,
    /// Cut the way the records cut it: see `request.json`.
    pub argv: Vec<String>,
    pub started_unix_ms: u64,
    pub timeout_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusReply {
    pub v: u32,
    pub shim_version: String,
    pub agent_version: Option<String>,
    pub sandbox: String,
    pub state: VmPhase,
    pub pid: u32,
    pub vm_pid: Option<u32>,
    pub started_unix_ms: u64,
    pub boot_ms: Option<f64>,
    pub idle_timeout_secs: u64,
    /// How long nothing has run. Zero while something runs or holds.
    pub idle_for_ms: u64,
    pub frozen: bool,
    /// Set when the agent stopped answering in time once.
    pub unhealthy: bool,
    pub execs: Vec<RunningExec>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecReply {
    pub exec: u64,
    /// Set on the first exec of a VM's life: how long its boot took.
    pub boot_ms: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaitReply {
    pub running: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KillReply {
    pub ended: Vec<u64>,
    /// Still running when the supervisor stopped waiting.
    pub pending: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamReply {
    pub exec: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FreezeReply {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThawReply {
    /// False when the freeze ended early, by its timeout or a shutdown, so
    /// a copy taken while it was believed held may not be consistent.
    pub held: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShutdownReply {
    /// The agent unmounted the writable disk, or made it read-only.
    pub clean: bool,
    /// The VM process had to be killed.
    pub forced: bool,
    pub detail: String,
}

/// What follows a reply on the same connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// An exec ended, and this is its record.
    Exit { result: ExecRecord },
}

/// `vm.json`: what the VM is doing. Advisory: the lock says whether a VM
/// is up, and this file only says more about one that is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VmState {
    pub v: u32,
    pub state: VmPhase,
    pub pid: u32,
    pub vm_pid: Option<u32>,
    pub pgid: u32,
    pub started_unix_ms: u64,
    pub ready_unix_ms: Option<u64>,
    pub boot_ms: Option<f64>,
    pub shim_version: String,
    pub agent_version: Option<String>,
    pub ctl_protocol: u32,
    pub idle_timeout_secs: u64,
    pub spec: String,
}

/// Why a VM ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// `enclo stop`.
    Stop,
    /// No command for the idle timeout.
    Idle,
    /// SIGTERM, SIGINT or SIGHUP to the supervisor.
    Signal,
    /// `enclo rm`.
    Remove,
    /// The end of `enclo run`, or of `enclo-shim run`.
    Run,
    /// The sandbox's directory was deleted under the VM.
    Removed,
    /// An idle VM restarted on a newer runtime.
    Upgrade,
    /// The guest stopped by itself.
    Guest,
    /// The VM process died.
    VmDied,
    BootFailed,
    HostDiskLow,
    /// The supervisor lost track of the VM.
    Lost,
    /// The sandbox's time to live ran out.
    Expired,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Stop => "stop",
            Reason::Idle => "idle",
            Reason::Signal => "signal",
            Reason::Remove => "remove",
            Reason::Run => "run",
            Reason::Removed => "removed",
            Reason::Upgrade => "upgrade",
            Reason::Guest => "guest",
            Reason::VmDied => "vm_died",
            Reason::BootFailed => "boot_failed",
            Reason::HostDiskLow => "host_disk_low",
            Reason::Lost => "lost",
            Reason::Expired => "expired",
        }
    }
}

/// The network stack's counters at the end of a VM's life.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NetCounters {
    pub frames_from_guest: u64,
    pub frames_to_guest: u64,
    pub bytes_from_guest: u64,
    pub bytes_to_guest: u64,
    pub tcp_accepted: u64,
    pub tcp_denied: u64,
    pub tcp_dial_failed: u64,
    pub tcp_bytes_up: u64,
    pub tcp_bytes_down: u64,
    pub dns_queries: u64,
    pub dns_answers: u64,
    pub dns_dropped: u64,
    /// Answers that pointed into a refused range and became `NXDOMAIN`.
    #[serde(default)]
    pub dns_refused: u64,
    /// Answers that came from the system's resolvers, the fallback.
    #[serde(default)]
    pub dns_system: u64,
}

/// `last.json`: how the last VM ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LastShutdown {
    pub v: u32,
    pub reason: Reason,
    pub clean: bool,
    pub forced: bool,
    pub detail: String,
    pub started_unix_ms: u64,
    pub ended_unix_ms: u64,
    pub uptime_ms: u64,
    pub boot_ms: Option<f64>,
    pub execs_total: u64,
    pub net: Option<NetCounters>,
}

/// One command as `request.json` keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedCommand {
    pub argv: Vec<String>,
    pub cwd: String,
    pub timeout_secs: u64,
}

/// `request.json`: what an exec was asked to run. There is no environment
/// in it, since that can hold secrets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestRecord {
    pub v: u32,
    pub exec: u64,
    pub kind: ExecKind,
    pub commands: Vec<RecordedCommand>,
    pub started_unix_ms: u64,
}

/// How a command, or a whole exec, ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Ran and returned an exit code.
    Exited,
    /// Ended by a signal inside the guest.
    Signaled,
    /// Still running when its time was up.
    TimedOut,
    /// Never started, because the job stopped before its turn.
    NotRun,
    /// The sandbox went down while it ran, so it has no exit status.
    SandboxStopped,
    /// enclo could not run it or could not learn how it ended.
    Failed,
}

/// What ended a command early, when something did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndedBy {
    Timeout,
    Kill,
    Shutdown,
}

/// How one command of an exec ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRecord {
    pub status: Status,
    /// The command's exit code, or 128 plus the signal number when a signal
    /// ended it. `None` when it timed out or never ran.
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub duration_ms: u64,
    /// What the command wrote, including what the output limit cut.
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl CommandRecord {
    pub fn not_run() -> CommandRecord {
        CommandRecord {
            status: Status::NotRun,
            exit_code: None,
            signal: None,
            duration_ms: 0,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    fn succeeded(&self) -> bool {
        self.status == Status::Exited && self.exit_code == Some(0)
    }
}

/// `result.json`: how an exec ended. Written once, by a rename, and never
/// changed. A file written by 0.1.0 has neither `error_code` nor
/// `ended_by`, and reads with both empty.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecRecord {
    pub sandbox: String,
    pub exec: u64,
    /// The status of the first command that did not succeed, or of the
    /// last command when all did.
    pub status: Status,
    /// The command's own code, 124 for a timeout, 125 when enclo failed or
    /// the sandbox went down.
    pub exit_code: i32,
    pub signal: Option<i32>,
    pub timed_out: bool,
    /// Why there is no exit status of the command's own, when `status` is
    /// `failed` or `sandbox_stopped`.
    pub error: Option<String>,
    /// Time spent in the commands.
    pub duration_ms: u64,
    /// The boot, on the first exec of a VM's life only.
    pub boot_ms: Option<f64>,
    /// From the exec request to the result.
    pub total_ms: u64,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub commands: Vec<CommandRecord>,
    /// The code of `error`, as a word of [`Code`].
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub ended_by: Option<EndedBy>,
}

/// What a command that was running when its VM went down is told.
pub const SANDBOX_STOPPED_TEXT: &str = "the sandbox shut itself down or restarted before the \
    command finished, so the command has no exit status. The files in the sandbox are kept, \
    except what was written in its last seconds";

/// What a command that was running when its sandbox was shut down is told.
pub const SHUT_DOWN_TEXT: &str = "the sandbox was shut down while the command ran";

/// What an exec whose supervisor vanished is told by the next one.
pub const LOST_TEXT: &str = "the sandbox went down while this command ran: its process was \
    killed or the machine restarted";

impl ExecRecord {
    /// A record for an exec that enclo could not run or lost track of.
    pub fn failed(sandbox: &str, exec: u64, error: impl Into<String>, code: Code) -> ExecRecord {
        ExecRecord {
            sandbox: sandbox.to_owned(),
            exec,
            status: Status::Failed,
            exit_code: EXIT_FAILED,
            signal: None,
            timed_out: false,
            error: Some(error.into()),
            duration_ms: 0,
            boot_ms: None,
            total_ms: 0,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            commands: Vec::new(),
            error_code: Some(code.as_str().to_owned()),
            ended_by: None,
        }
    }

    /// The record for an exec found without a result when its supervisor
    /// is gone.
    pub fn lost(sandbox: &str, exec: u64) -> ExecRecord {
        ExecRecord::failed(sandbox, exec, LOST_TEXT, Code::Unavailable)
    }

    /// Whether every command ran and exited with status zero.
    pub fn succeeded(&self) -> bool {
        self.status == Status::Exited && self.exit_code == 0
    }
}

/// Folds the commands of one exec into its record.
pub fn summarize(
    sandbox: &str,
    exec: u64,
    commands: Vec<CommandRecord>,
    boot_ms: Option<f64>,
    total_ms: u64,
) -> ExecRecord {
    // The command that decides: the first one that did not succeed, or the
    // last one when they all did.
    let Some(decisive) = commands
        .iter()
        .find(|c| !c.succeeded())
        .or(commands.last())
        .cloned()
    else {
        return ExecRecord::failed(sandbox, exec, "the exec lists no commands", Code::Internal);
    };

    let mut record = ExecRecord {
        sandbox: sandbox.to_owned(),
        exec,
        status: decisive.status,
        exit_code: EXIT_FAILED,
        signal: None,
        timed_out: false,
        error: None,
        duration_ms: commands.iter().map(|c| c.duration_ms).sum(),
        boot_ms,
        total_ms,
        stdout_bytes: commands.iter().map(|c| c.stdout_bytes).sum(),
        stderr_bytes: commands.iter().map(|c| c.stderr_bytes).sum(),
        stdout_truncated: commands.iter().any(|c| c.stdout_truncated),
        stderr_truncated: commands.iter().any(|c| c.stderr_truncated),
        commands,
        error_code: None,
        ended_by: None,
    };
    match (decisive.status, decisive.exit_code) {
        (Status::Exited, Some(code)) => record.exit_code = code,
        (Status::Signaled, code) => {
            let signal = decisive.signal.unwrap_or(0);
            record.exit_code = code.unwrap_or(128 + signal);
            record.signal = Some(signal);
        }
        (Status::TimedOut, _) => {
            record.exit_code = EXIT_TIMED_OUT;
            record.timed_out = true;
        }
        (Status::SandboxStopped, _) => {
            record.error = Some(SANDBOX_STOPPED_TEXT.to_owned());
            record.error_code = Some(Code::Unavailable.as_str().to_owned());
        }
        _ => {
            record.status = Status::Failed;
            record.error = Some("the exec has a command with no outcome".to_owned());
            record.error_code = Some(Code::Internal.as_str().to_owned());
        }
    }
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(build: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> Vec<u8> {
        let mut bytes = Vec::new();
        build(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn frames_go_round_and_end_cleanly() {
        let mut bytes = wire(|w| write_json(w, &json!({"op": "status", "v": 1})));
        bytes.extend(wire(|w| write_data(w, CHANNEL_STDIN, b"hello")));
        bytes.extend(wire(|w| write_data(w, CHANNEL_STDIN, b"")));
        bytes.extend(wire(|w| write_data(w, CHANNEL_STDOUT, &[7u8; DATA_CHUNK])));
        let mut r = bytes.as_slice();
        assert_eq!(
            read_frame(&mut r).unwrap(),
            Frame::Json(json!({"op": "status", "v": 1}))
        );
        assert_eq!(
            read_frame(&mut r).unwrap(),
            Frame::Data {
                channel: 0,
                bytes: b"hello".to_vec()
            }
        );
        assert_eq!(
            read_frame(&mut r).unwrap(),
            Frame::Data {
                channel: 0,
                bytes: Vec::new()
            }
        );
        assert_eq!(
            read_frame(&mut r).unwrap(),
            Frame::Data {
                channel: 1,
                bytes: vec![7u8; DATA_CHUNK]
            }
        );
        assert_eq!(read_frame(&mut r).unwrap(), Frame::Eof);
    }

    #[test]
    fn the_length_counts_the_kind_byte_and_the_payload() {
        let bytes = wire(|w| write_data(w, 1, b"abc"));
        assert_eq!(&bytes[..4], &5u32.to_be_bytes());
        assert_eq!(bytes[4], KIND_DATA);
        assert_eq!(bytes[5], 1);
    }

    #[test]
    fn an_oversize_frame_is_refused_at_its_length() {
        let mut bytes = ((MAX_FRAME + 1) as u32).to_be_bytes().to_vec();
        bytes.push(KIND_JSON);
        let err = read_frame(&mut bytes.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("limit"), "{err}");

        // Nor can one be written, of either kind.
        let big = "x".repeat(MAX_FRAME);
        assert!(write_json(&mut Vec::new(), &json!({ "x": big })).is_err());
        assert!(write_data(&mut Vec::new(), 1, &vec![0; DATA_CHUNK + 1]).is_err());
    }

    #[test]
    fn a_torn_frame_is_an_error_and_not_the_end() {
        let whole = wire(|w| write_json(w, &json!({"op": "status"})));
        for cut in [1, 3, 4, 5, whole.len() - 1] {
            let err = read_frame(&mut &whole[..cut]).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "cut at {cut}");
        }
    }

    #[test]
    fn frames_that_are_not_what_they_claim_are_refused() {
        let frame = |kind: u8, payload: &[u8]| {
            let mut bytes = ((payload.len() + 1) as u32).to_be_bytes().to_vec();
            bytes.push(kind);
            bytes.extend_from_slice(payload);
            bytes
        };
        for bad in [
            frame(KIND_JSON, b"[1, 2]"),
            frame(KIND_JSON, b"{not json"),
            frame(KIND_DATA, b""),
            frame(b'X', b"{}"),
            0u32.to_be_bytes().to_vec(),
        ] {
            let err = read_frame(&mut bad.as_slice()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    fn round_trip(request: Request) {
        let value = serde_json::to_value(Envelope::new(request.clone())).unwrap();
        assert_eq!(value["v"], 1);
        assert_eq!(parse_request(value).unwrap(), request);
    }

    #[test]
    fn every_request_goes_through_serde() {
        round_trip(Request::Status {});
        round_trip(Request::Exec(ExecRequest {
            commands: vec![Command {
                argv: vec!["sh".into(), "-c".into(), "true".into()],
                env: vec!["A=1".into()],
                cwd: "/root".into(),
                user: String::new(),
                timeout_secs: 7,
            }],
            stop_on_failure: true,
            output_limit_bytes: Some(10),
            kill_grace_ms: Some(5000),
        }));
        round_trip(Request::Wait {
            exec: 3,
            block: true,
        });
        round_trip(Request::Kill(KillRequest {
            exec: None,
            signal: 15,
            grace_ms: 5000,
        }));
        round_trip(Request::Stream(StreamRequest {
            helper: Some("tar-in".into()),
            args: vec!["/root/x".into()],
            argv: None,
            timeout_secs: Some(60),
        }));
        round_trip(Request::Stream(StreamRequest {
            helper: None,
            args: Vec::new(),
            argv: Some(vec!["cat".into()]),
            timeout_secs: None,
        }));
        round_trip(Request::Freeze { timeout_ms: 1000 });
        round_trip(Request::Thaw {});
        round_trip(Request::Shutdown(ShutdownRequest {
            grace_ms: 0,
            reason: Some(Reason::Remove),
            if_idle: true,
        }));
    }

    #[test]
    fn requests_fill_in_their_defaults_and_ignore_what_they_do_not_know() {
        let request = parse_request(json!({
            "v": 1, "op": "exec", "commands": [{"argv": ["true"]}], "from_the_future": true
        }))
        .unwrap();
        let Request::Exec(exec) = request else {
            panic!("{request:?}")
        };
        assert_eq!(exec.commands[0].timeout_secs, 120);
        assert_eq!(exec.output_limit_bytes, None);
        assert!(!exec.stop_on_failure);

        let Request::Kill(kill) = parse_request(json!({"v": 1, "op": "kill"})).unwrap() else {
            panic!()
        };
        assert_eq!((kill.exec, kill.signal, kill.grace_ms), (None, 15, 5000));
        let Request::Shutdown(down) = parse_request(json!({"v": 1, "op": "shutdown"})).unwrap()
        else {
            panic!()
        };
        assert_eq!((down.grace_ms, down.reason), (5000, None));
    }

    #[test]
    fn an_unknown_version_is_not_supported_and_says_which_are() {
        let failure = parse_request(json!({"v": 2, "op": "launch_rockets"})).unwrap_err();
        assert_eq!(failure.code, Code::NotSupported);
        assert_eq!(failure.supported, Some([1, 1]));
        let reply = failure.reply();
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["code"], "not_supported");
        assert_eq!(reply["supported"], json!([1, 1]));

        let failure = parse_request(json!({"op": "status"})).unwrap_err();
        assert_eq!(failure.code, Code::InvalidArgument);
        let failure = parse_request(json!({"v": 1, "op": "launch_rockets"})).unwrap_err();
        assert_eq!(failure.code, Code::InvalidArgument);
    }

    fn record() -> ExecRecord {
        let command = CommandRecord {
            status: Status::Exited,
            exit_code: Some(0),
            signal: None,
            duration_ms: 5,
            stdout_bytes: 3,
            stderr_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
        };
        summarize("sb_k3m9x2pq", 4, vec![command], Some(140.5), 9)
    }

    #[test]
    fn every_reply_goes_through_serde() {
        fn back<T: DeserializeOwned + Serialize + PartialEq + fmt::Debug>(body: T) {
            let value = ok_reply(&body);
            assert_eq!(value["ok"], true);
            assert_eq!(parse_reply::<T>(value).unwrap(), body);
        }
        back(StatusReply {
            v: 1,
            shim_version: "0.1.0".into(),
            agent_version: Some("0.1.0".into()),
            sandbox: "sb_k3m9x2pq".into(),
            state: VmPhase::Running,
            pid: 10,
            vm_pid: Some(11),
            started_unix_ms: 1,
            boot_ms: Some(140.0),
            idle_timeout_secs: 900,
            idle_for_ms: 0,
            frozen: false,
            unhealthy: false,
            execs: vec![RunningExec {
                exec: 1,
                kind: ExecKind::Stream,
                argv: vec!["cat".into()],
                started_unix_ms: 2,
                timeout_secs: 60,
            }],
        });
        back(ExecReply {
            exec: 1,
            boot_ms: None,
        });
        back(WaitReply { running: true });
        back(KillReply {
            ended: vec![1],
            pending: vec![2],
        });
        back(StreamReply { exec: 3 });
        back(FreezeReply {});
        back(ThawReply { held: false });
        back(ShutdownReply {
            clean: true,
            forced: false,
            detail: String::new(),
        });

        let failure = Failure::new(Code::Conflict, "the sandbox is stopping").retry();
        assert_eq!(parse_reply::<WaitReply>(failure.reply()), Err(failure));

        let event = Event::Exit { result: record() };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["event"], "exit");
        assert_eq!(serde_json::from_value::<Event>(value).unwrap(), event);
    }

    #[test]
    fn the_state_files_go_through_serde() {
        let state = VmState {
            v: 1,
            state: VmPhase::Booting,
            pid: 1,
            vm_pid: None,
            pgid: 1,
            started_unix_ms: 5,
            ready_unix_ms: None,
            boot_ms: None,
            shim_version: "0.1.0".into(),
            agent_version: None,
            ctl_protocol: CTL_PROTOCOL,
            idle_timeout_secs: 900,
            spec: "/x/run/spec.json".into(),
        };
        let text = serde_json::to_string(&state).unwrap();
        assert!(text.contains(r#""state":"booting""#), "{text}");
        assert_eq!(serde_json::from_str::<VmState>(&text).unwrap(), state);

        let last = LastShutdown {
            v: 1,
            reason: Reason::HostDiskLow,
            clean: true,
            forced: false,
            detail: String::new(),
            started_unix_ms: 1,
            ended_unix_ms: 2,
            uptime_ms: 1,
            boot_ms: Some(1.5),
            execs_total: 3,
            net: Some(NetCounters::default()),
        };
        let text = serde_json::to_string(&last).unwrap();
        assert!(text.contains(r#""reason":"host_disk_low""#), "{text}");
        assert_eq!(serde_json::from_str::<LastShutdown>(&text).unwrap(), last);
    }

    #[test]
    fn a_result_written_by_0_1_0_still_reads() {
        // What 0.1.0 wrote for `enclo exec ID 'echo hi'`.
        let text = r#"{
          "sandbox": "sb_k3m9x2pq",
          "exec": 1,
          "status": "exited",
          "exit_code": 0,
          "signal": null,
          "timed_out": false,
          "error": null,
          "duration_ms": 12,
          "boot_ms": 141.3,
          "total_ms": 190,
          "stdout_bytes": 3,
          "stderr_bytes": 0,
          "stdout_truncated": false,
          "stderr_truncated": false,
          "commands": [
            {
              "status": "exited",
              "exit_code": 0,
              "signal": null,
              "duration_ms": 12,
              "stdout_bytes": 3,
              "stderr_bytes": 0,
              "stdout_truncated": false,
              "stderr_truncated": false
            }
          ]
        }"#;
        let record: ExecRecord = serde_json::from_str(text).unwrap();
        assert!(record.succeeded());
        assert_eq!(record.error_code, None);
        assert_eq!(record.ended_by, None);
        assert_eq!(record.commands.len(), 1);
    }

    #[test]
    fn every_code_goes_round() {
        for code in Code::ALL {
            assert_eq!(Code::parse(code.as_str()), Some(code));
            let value = serde_json::to_value(code).unwrap();
            assert_eq!(value, json!(code.as_str()));
            assert_eq!(serde_json::from_value::<Code>(value).unwrap(), code);
        }
        assert_eq!(Code::parse("teapot"), None);
    }

    #[test]
    fn the_command_that_decides_the_record_is_the_first_that_failed() {
        let ran = |status, exit_code, signal| CommandRecord {
            status,
            exit_code,
            signal,
            ..CommandRecord::not_run()
        };
        let all_ok = record();
        assert!(all_ok.succeeded());
        assert_eq!(all_ok.boot_ms, Some(140.5));

        let timed = summarize(
            "sb",
            1,
            vec![
                ran(Status::Exited, Some(0), None),
                ran(Status::TimedOut, None, None),
                CommandRecord::not_run(),
            ],
            None,
            0,
        );
        assert_eq!((timed.status, timed.exit_code), (Status::TimedOut, 124));
        assert!(timed.timed_out);

        let killed = summarize(
            "sb",
            1,
            vec![ran(Status::Signaled, Some(143), Some(15))],
            None,
            0,
        );
        assert_eq!((killed.exit_code, killed.signal), (143, Some(15)));

        let stopped = summarize(
            "sb",
            1,
            vec![ran(Status::SandboxStopped, None, None)],
            None,
            0,
        );
        assert_eq!(
            (stopped.status, stopped.exit_code),
            (Status::SandboxStopped, 125)
        );
        assert_eq!(stopped.error_code.as_deref(), Some("unavailable"));

        let lost = ExecRecord::lost("sb", 9);
        assert_eq!((lost.status, lost.exit_code), (Status::Failed, 125));
        assert_eq!(lost.error.as_deref(), Some(LOST_TEXT));
        assert_eq!(lost.error_code.as_deref(), Some("unavailable"));
    }
}
