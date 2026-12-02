//! The request and response bodies of `/v1`, as JSON.
//!
//! Every type here derives its schema, and `openapi.rs` collects them into
//! the document checked in as `openapi.json`. Fields are added and never
//! repurposed. A field a daemon does not have yet is refused with
//! `not_supported`, never dropped: see [`CreateSandbox`].
//!
//! Byte content that may not be text, which is exec output and file
//! content, travels as [`Data`]: UTF-8 text when it is valid UTF-8, base64
//! when it is not.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The body of every failure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ErrorDetail {
    /// A stable word a client branches on.
    pub code: ErrorCode,
    /// A sentence for a person.
    pub message: String,
    /// Names this request in the daemon's log.
    pub request_id: String,
    /// The same request may succeed when sent again shortly: the sandbox
    /// was booting, shutting down or being copied.
    #[serde(default)]
    pub retry: bool,
}

/// The codes of [the API document](05-control-plane-api.md#conventions).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Conflict,
    NotFound,
    InvalidArgument,
    Unavailable,
    QuotaExceeded,
    NotSupported,
    InsufficientStorage,
    ImageNotFound,
    UnsafePath,
    HostFull,
    PolicyDenied,
    Internal,
}

impl ErrorCode {
    pub const ALL: [ErrorCode; 12] = [
        ErrorCode::Conflict,
        ErrorCode::NotFound,
        ErrorCode::InvalidArgument,
        ErrorCode::Unavailable,
        ErrorCode::QuotaExceeded,
        ErrorCode::NotSupported,
        ErrorCode::InsufficientStorage,
        ErrorCode::ImageNotFound,
        ErrorCode::UnsafePath,
        ErrorCode::HostFull,
        ErrorCode::PolicyDenied,
        ErrorCode::Internal,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::Conflict => "conflict",
            ErrorCode::NotFound => "not_found",
            ErrorCode::InvalidArgument => "invalid_argument",
            ErrorCode::Unavailable => "unavailable",
            ErrorCode::QuotaExceeded => "quota_exceeded",
            ErrorCode::NotSupported => "not_supported",
            ErrorCode::InsufficientStorage => "insufficient_storage",
            ErrorCode::ImageNotFound => "image_not_found",
            ErrorCode::UnsafePath => "unsafe_path",
            ErrorCode::HostFull => "host_full",
            ErrorCode::PolicyDenied => "policy_denied",
            ErrorCode::Internal => "internal",
        }
    }

    pub fn parse(text: &str) -> Option<ErrorCode> {
        ErrorCode::ALL.into_iter().find(|c| c.as_str() == text)
    }

    /// The HTTP status a failure with this code is sent with.
    pub fn status(self) -> u16 {
        match self {
            ErrorCode::InvalidArgument | ErrorCode::UnsafePath => 400,
            ErrorCode::PolicyDenied => 403,
            ErrorCode::NotFound | ErrorCode::ImageNotFound => 404,
            ErrorCode::Conflict => 409,
            ErrorCode::QuotaExceeded => 429,
            ErrorCode::Internal => 500,
            ErrorCode::NotSupported => 501,
            ErrorCode::Unavailable | ErrorCode::HostFull => 503,
            ErrorCode::InsufficientStorage => 507,
        }
    }
}

/// Bytes that may not be text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Data {
    /// The bytes were valid UTF-8, and this is them.
    Utf8(String),
    /// The bytes, as standard base64 with padding.
    Base64(String),
}

/// `POST /v1/sandboxes`.
///
/// This is the full shape of the design. A field a daemon cannot honour yet
/// is refused with `not_supported`: `secrets` and `volumes` that are not
/// empty, an `image` other than the ones there are, a policy other than
/// `public` and `none`, and a `disk_mib` other than the one size. A field
/// this daemon does not know at all is refused the same way, since it is
/// most likely a newer client's.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateSandbox {
    /// The image: an OCI reference such as `python:3.12`, pulled and built
    /// when it is not built already, or `wolfi`, the image that comes with
    /// enclo. Absent means a copy's source's image, or `wolfi`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<Resources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkRequest>,
    /// Not supported yet. Must be absent or empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<Object>)]
    pub secrets: Vec<serde_json::Value>,
    /// Not supported yet. Must be absent or empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<Object>)]
    pub volumes: Vec<serde_json::Value>,
    /// The time to live, such as `4h`, counted in wall time from creation.
    /// `0` means none. Absent means the default, which a sandbox with a
    /// name does not get.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
    /// How long the VM stays up with no command, such as `30m`. `0` means
    /// for ever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// A name, unique on this host: a lowercase letter, then up to 31
    /// lowercase letters, digits and hyphens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Start from a copy of this sandbox's disk, by id or name. The copy
    /// is consistent even while that sandbox runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// A sandbox's size. On a create, a field left out takes the default, or
/// what the sandbox in `from` has.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,
    /// The writable disk. One size exists, which `GET /v1/node` reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_mib: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NetworkRequest {
    /// `public`, the default, `none`, or `open` where the host's config
    /// enables it. `open` is refused with `policy_denied` otherwise, and
    /// always for a sandbox labelled `made-by: mcp`. A copy keeps its
    /// source's policy unless this names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
}

/// An image a sandbox can boot, as `GET /v1/images` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ImageInfo {
    /// `img_bundled`, or `img_` and twelve hex digits of the digest.
    pub id: String,
    /// The manifest digest, for a pulled image.
    pub digest: Option<String>,
    /// The references it was pulled as, newest first: `python:3.12`.
    pub references: Vec<String>,
    /// The OCI architecture: `arm64` or `amd64`.
    pub arch: String,
    /// The size of its root image.
    pub size_bytes: u64,
    pub created_at: Option<String>,
    /// How many sandboxes boot from it.
    pub sandboxes: u64,
    /// Whether it is the Wolfi image that comes with enclo.
    pub bundled: bool,
}

/// `GET /v1/images`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ImageList {
    pub images: Vec<ImageInfo>,
}

/// `POST /v1/images`: pull an image and build its root image.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PullImage {
    /// A reference: `python:3.12`, `ghcr.io/owner/tool@sha256:...`.
    pub image: String,
}

/// `PATCH /v1/sandboxes/{id}`. A field left out is left as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PatchSandbox {
    /// Replaces the labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
    /// A new time to live, counted from creation. `0` means none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
    /// Takes effect at the next boot of the VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout: Option<String>,
}

/// The states of [the runtime document](02-sandbox-runtime.md#lifecycle)
/// that a sandbox can be in today, and `busy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SandboxState {
    Creating,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
    Removing,
    /// Its disk is held by something that is not its VM: a copy for a
    /// `from`, or a removal.
    Busy,
}

impl SandboxState {
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxState::Creating => "creating",
            SandboxState::Starting => "starting",
            SandboxState::Running => "running",
            SandboxState::Stopping => "stopping",
            SandboxState::Stopped => "stopped",
            SandboxState::Failed => "failed",
            SandboxState::Removing => "removing",
            SandboxState::Busy => "busy",
        }
    }
}

/// A sandbox.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Sandbox {
    /// Such as `sb_k3m9x2pq`.
    pub id: String,
    pub name: Option<String>,
    pub state: SandboxState,
    /// Why it is `failed`, or why it last stopped: `host_restarted`,
    /// `shim_exited`, `boot_failed`, `idle`, `expired` and the like.
    pub reason: Option<String>,
    pub image: String,
    pub network: NetworkInfo,
    pub resources: ResourcesInfo,
    pub labels: BTreeMap<String, String>,
    /// RFC 3339, UTC.
    pub created_at: String,
    /// When a command last started, or its VM last shut down. RFC 3339.
    pub last_used_at: Option<String>,
    /// The time to live in seconds, or `None` for none.
    pub ttl_secs: Option<u64>,
    /// When it is stopped and removed. RFC 3339.
    pub expires_at: Option<String>,
    /// How long its VM stays up with no command. Zero means for ever.
    pub idle_timeout_secs: u64,
    /// The sandbox whose disk this one started as a copy of.
    pub forked_from: Option<String>,
    /// How many commands run in it now.
    pub running_execs: u64,
    /// What it takes on the host: its disk, which is sparse, and the output
    /// of its commands.
    pub disk_bytes: u64,
    /// The version of the shim its VM runs, while it runs.
    pub shim_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NetworkInfo {
    pub policy: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ResourcesInfo {
    pub cpus: u8,
    pub memory_mib: u32,
    pub disk_mib: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SandboxList {
    pub sandboxes: Vec<Sandbox>,
}

/// `POST /v1/sandboxes/{id}/stop`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StopSandbox {
    /// What its processes get between SIGTERM and SIGKILL. Default 5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_secs: Option<u32>,
    /// Stop only if no command runs, and refuse with `conflict` otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub if_idle: bool,
}

/// How a stop went.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Stopped {
    pub sandbox: Sandbox,
    /// False when there was no VM to stop.
    pub was_running: bool,
    /// The guest unmounted its disk, or made it read-only.
    pub clean: bool,
    /// A process had to be killed.
    pub forced: bool,
    pub detail: String,
}

/// `POST /v1/sandboxes/prune`: removes sandboxes that tools made for one
/// use and nobody used since.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PruneRequest {
    pub older_than_days: u64,
    /// Only sandboxes whose `made-by` label is one of these.
    pub made_by: Vec<String>,
    #[serde(default)]
    pub dry_run: bool,
    /// The most to remove in one call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Ids never removed, such as the client's current sandbox.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PruneReport {
    pub removed: Vec<PrunedSandbox>,
    pub kept: Vec<KeptSandbox>,
    pub failed: Vec<KeptSandbox>,
    pub dry_run: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PrunedSandbox {
    pub id: String,
    pub made_by: Option<String>,
    pub last_used_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct KeptSandbox {
    pub id: String,
    pub reason: String,
}

/// `POST /v1/sandboxes/{id}/execs`: one process to start.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartExec {
    /// The program and its arguments. `["sh", "-c", LINE]` runs a shell
    /// line.
    pub argv: Vec<String>,
    /// Absolute, in the sandbox. Default the home directory of the user it
    /// runs as, `/home/user` in enclo's image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Added to the image's environment, and replacing it where a key is
    /// the same. `PATH`, `HOME`, `USER` and `LOGNAME` are set when this
    /// leaves them out.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Who runs it: a user name or a uid in the sandbox, such as `root`.
    /// Default the image's own user, `user` in enclo's image, and root in an
    /// image that names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Default 600, at most a day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Not supported until the WebSocket stream of milestone 2. Must be
    /// absent or false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdin: bool,
    /// Not supported until milestone 2. Must be absent or false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tty: bool,
}

/// `POST /v1/sandboxes/{id}/run`: start, wait, and return the output so
/// far. The fields of [`StartExec`], and two more.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RunExec {
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdin: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tty: bool,
    /// How long to wait for the process to end. Default 45000, at most
    /// 60000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// How much of each stream to return, at most. When there is more, the
    /// start and the end are kept. Default 30000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

impl RunExec {
    /// A run of `exec`, with the default wait and size.
    pub fn of(exec: StartExec) -> RunExec {
        RunExec {
            argv: exec.argv,
            cwd: exec.cwd,
            env: exec.env,
            user: exec.user,
            timeout_secs: exec.timeout_secs,
            stdin: exec.stdin,
            tty: exec.tty,
            wait_ms: None,
            max_bytes: None,
        }
    }

    /// The process it starts.
    pub fn start(&self) -> StartExec {
        StartExec {
            argv: self.argv.clone(),
            cwd: self.cwd.clone(),
            env: self.env.clone(),
            user: self.user.clone(),
            timeout_secs: self.timeout_secs,
            stdin: self.stdin,
            tty: self.tty,
        }
    }
}

/// How an exec stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExecState {
    Running,
    /// It returned an exit code.
    Exited,
    /// A signal ended it inside the guest.
    Signaled,
    TimedOut,
    /// It never started.
    NotRun,
    /// The sandbox went down while it ran.
    SandboxStopped,
    /// enclo could not run it, or could not learn how it ended.
    Failed,
}

/// What ended a process that did not end by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EndedBy {
    Timeout,
    Kill,
    Shutdown,
}

/// An exec.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Exec {
    pub sandbox: String,
    /// Its number in the sandbox, from 1.
    pub id: u64,
    pub state: ExecState,
    /// Present once it ended.
    pub result: Option<ExecResult>,
}

/// How an exec ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ExecResult {
    /// The process's own code, 124 for a timeout, 125 when enclo failed or
    /// the sandbox went down.
    pub exit_code: i32,
    pub signal: Option<i32>,
    pub timed_out: bool,
    /// Why there is no exit code of the process's own.
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub ended_by: Option<EndedBy>,
    pub duration_ms: u64,
    /// The boot, on the first exec of a VM's life only.
    pub boot_ms: Option<f64>,
    pub total_ms: u64,
    /// How much each stream wrote, kept or not.
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    /// Whether a stream was cut at the output limit.
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ExecList {
    pub execs: Vec<Exec>,
}

/// A stretch of one output stream. When it was longer than asked for,
/// `head` is its start, `tail` its end and `omitted` the bytes between.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Chunk {
    /// The offset `head` starts at.
    pub offset: u64,
    pub head: Data,
    pub omitted: u64,
    pub tail: Data,
    /// The offset to ask for next.
    pub next: u64,
}

/// `GET .../execs/{eid}/output` and `POST .../run`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Output {
    pub exec: Exec,
    pub stdout: Chunk,
    pub stderr: Chunk,
}

/// `POST .../execs/{eid}/signal`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SignalExec {
    /// `TERM`, the default, which is followed by `KILL` after a grace
    /// period. No other signal is supported yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Signalled {
    /// It was running and has ended.
    pub ended: bool,
    /// It was still running when the daemon stopped waiting.
    pub pending: bool,
}

/// `GET .../files?path=` of a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileContent {
    pub path: String,
    /// The whole file's size.
    pub size: u64,
    /// Its first `max_bytes` bytes, or all of it.
    pub data: Data,
    pub truncated: bool,
}

/// `GET .../files?path=&list=true` of a directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileList {
    pub path: String,
    pub entries: Vec<FileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileEntry {
    pub name: String,
    /// `file`, `dir`, `link` or `other`.
    pub kind: String,
    pub size: u64,
    /// Unix seconds.
    pub modified: i64,
}

/// What a `PUT .../files` of one file wrote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileWritten {
    pub path: String,
    pub bytes: u64,
}

/// What a tar stream into a sandbox, or out of it, carried.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TarSummary {
    /// Absolute: a path under `~` is given in full, as the sandbox
    /// expanded it.
    pub path: String,
    /// The exec that carried the stream in the sandbox.
    pub exec: u64,
    pub files: u64,
    pub dirs: u64,
    pub links: u64,
    pub bytes: u64,
    /// Members the extractor left out.
    pub skipped: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileRemoved {
    pub path: String,
}

/// `GET /v1/node`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Node {
    /// The daemon's version, which every client reads when it connects.
    pub version: String,
    pub api: String,
    pub os: String,
    pub arch: String,
    pub pid: u32,
    /// RFC 3339.
    pub started_at: String,
    pub capacity: Capacity,
    pub disk: DiskInfo,
    pub health: Health,
    pub images: Vec<String>,
    pub policies: Vec<String>,
}

/// What the host gives sandboxes, and what running ones hold.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Capacity {
    pub host_cpus: u32,
    pub host_memory_mib: u64,
    /// The most vCPUs running sandboxes may hold together.
    pub cpus: u32,
    /// The most memory running sandboxes may hold together.
    pub memory_mib: u64,
    pub committed_cpus: u32,
    pub committed_memory_mib: u64,
    pub running_sandboxes: u64,
    /// The largest one sandbox may be.
    pub max_sandbox_cpus: u8,
    pub max_sandbox_memory_mib: u32,
    pub default_cpus: u8,
    pub default_memory_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DiskInfo {
    /// The one size a sandbox's writable disk has.
    pub sandbox_disk_mib: u64,
    /// Free space where sandboxes live.
    pub free_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Health {
    pub ok: bool,
    pub checks: Vec<HealthCheck>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HealthCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}
