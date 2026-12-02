//! Execs: start, run, read output by offset, end, list.
//!
//! An exec is the one the supervisor keeps in the sandbox's `execs/<n>/`,
//! as for the interim command, and its id is that number. Its output is
//! the two files there, read by offset, so a client that lost its
//! connection, or a daemon that restarted, reads on from where it was. The
//! supervisor keeps the last 20 execs of a sandbox, and an older one is
//! `not_found`.
//!
//! Output does not wrap: each stream keeps the first 16 MiB the process
//! wrote and counts the rest, and the exec's result says the stream was
//! cut. So an offset is never behind what is kept, and no gap marker is
//! needed.
//!
//! What this file leaves out: stdin and a terminal, which arrive with the
//! WebSocket stream of milestone 2, and signals other than the TERM that
//! is followed by KILL.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use enclo_api::query::OutputQuery;
use enclo_api::types::{
    Chunk, Data, EndedBy as ApiEndedBy, Exec, ExecResult as ApiResult, ExecState, Output, RunExec,
    Signalled, StartExec,
};
use enclo_store::ExecRow;
use serde_json::json;

use super::sandboxes::{admit, booted};
use super::{Daemon, now_secs};
use crate::error::{Code, coded};
use crate::exec::{self, CommandSpec, EndedBy, ExecResult, Request, Status};
use crate::home::Dist;
use crate::id::SandboxId;
use crate::{base64, output, vm};

/// The longest `run` and `output` hold a request.
pub const MAX_WAIT_MS: u64 = 60_000;
/// How long `run` waits by default: what the MCP server's `run` tool waits.
pub const RUN_WAIT_MS: u64 = 45_000;
/// How much of each stream `run` returns by default.
pub const RUN_MAX_BYTES: u64 = 30_000;
/// How much of each stream `output` returns by default, and at most.
pub const OUTPUT_MAX_BYTES: u64 = 1024 * 1024;
pub const OUTPUT_LIMIT_BYTES: u64 = 8 * 1024 * 1024;
/// How often a held `output` looks again.
const LOOK_EVERY: Duration = Duration::from_millis(25);

/// The request the supervisor is sent for `start`.
pub fn request_of(start: &StartExec) -> Result<Request> {
    if start.stdin || start.tty {
        return Err(coded(
            Code::NotSupported,
            "`stdin` and `tty` are not supported yet. They arrive with the exec stream",
        ));
    }
    let mut command = CommandSpec::argv(start.argv.clone());
    if let Some(cwd) = &start.cwd {
        command.cwd = cwd.clone();
    }
    if let Some(timeout) = start.timeout_secs {
        command.timeout_secs = timeout;
    }
    if let Some(user) = &start.user {
        command.user = user.clone();
    }
    // The agent puts the image's environment before these and fills in
    // `HOME` and the like after, so `HOME` given here wins.
    command.env.extend(
        start
            .env
            .iter()
            .map(|(key, value)| format!("{key}={value}")),
    );
    let request = Request::one(command);
    request.check()?;
    Ok(request)
}

/// Starts `request` and returns its number, booting the sandbox when it is
/// stopped, after admission.
pub fn start_request(
    d: &Daemon,
    id: &SandboxId,
    request: &Request,
    deadline: Instant,
) -> Result<u64> {
    let dist = Dist::find(&d.home)?;
    let request = &with_image_env(d, id, request);
    let reserved = admit(d, id)?;
    let number = exec::start_by(&d.home, &dist, id, request, deadline)?;
    if reserved.is_some() {
        booted(d, id);
    }
    drop(reserved);
    let argv = request
        .commands
        .first()
        .map(|c| c.argv.clone())
        .unwrap_or_default();
    let _ = d.db().insert_exec(&ExecRow {
        sandbox_id: id.as_str().to_owned(),
        number,
        argv,
        state: "running".to_owned(),
        exit_code: None,
        started_at: now_secs(),
        ended_at: None,
    });
    d.event("exec.started", Some(id.as_str()), json!({"exec": number}));
    Ok(number)
}

/// `request` with the sandbox's image environment in front of each
/// command's own, so `PATH` and the like are the image's unless the
/// command sets them. A sandbox of the bundled image has none.
fn with_image_env(d: &Daemon, id: &SandboxId, request: &Request) -> Request {
    let image_env = crate::store::load(&d.home, id)
        .map(|meta| meta.image_env)
        .unwrap_or_default();
    let mut request = request.clone();
    if !image_env.is_empty() {
        for command in &mut request.commands {
            let own = std::mem::take(&mut command.env);
            command.env = image_env.iter().cloned().chain(own).collect();
        }
    }
    request
}

/// `POST .../execs`.
pub fn start(d: &Daemon, id: &SandboxId, start: &StartExec) -> Result<Exec> {
    let request = request_of(start)?;
    let number = start_request(d, id, &request, Instant::now() + vm::START_WAIT)?;
    Ok(Exec {
        sandbox: id.to_string(),
        id: number,
        state: ExecState::Running,
        result: None,
    })
}

/// `POST .../run`.
pub fn run(d: &Daemon, id: &SandboxId, run: &RunExec) -> Result<Output> {
    let request = request_of(&run.start())?;
    let number = start_request(d, id, &request, Instant::now() + vm::START_WAIT)?;
    output(
        d,
        id,
        number,
        &OutputQuery {
            wait_ms: Some(run.wait_ms.unwrap_or(RUN_WAIT_MS)),
            max_bytes: Some(run.max_bytes.unwrap_or(RUN_MAX_BYTES)),
            ends: Some(true),
            ..OutputQuery::default()
        },
        true,
    )
}

/// The API's state of a result.
fn state_of(result: &ExecResult) -> ExecState {
    match result.status {
        Status::Exited => ExecState::Exited,
        Status::Signaled => ExecState::Signaled,
        Status::TimedOut => ExecState::TimedOut,
        Status::NotRun => ExecState::NotRun,
        Status::SandboxStopped => ExecState::SandboxStopped,
        Status::Failed => ExecState::Failed,
    }
}

/// An exec as the API shows it.
pub fn view(id: &SandboxId, number: u64, result: Option<&ExecResult>) -> Exec {
    Exec {
        sandbox: id.to_string(),
        id: number,
        state: result.map_or(ExecState::Running, state_of),
        result: result.map(|r| ApiResult {
            exit_code: r.exit_code,
            signal: r.signal,
            timed_out: r.timed_out,
            error: r.error.clone(),
            error_code: r.error_code.clone(),
            ended_by: r.ended_by.map(|e| match e {
                EndedBy::Timeout => ApiEndedBy::Timeout,
                EndedBy::Kill => ApiEndedBy::Kill,
                EndedBy::Shutdown => ApiEndedBy::Shutdown,
            }),
            duration_ms: r.duration_ms,
            boot_ms: r.boot_ms,
            total_ms: r.total_ms,
            stdout_bytes: r.stdout_bytes,
            stderr_bytes: r.stderr_bytes,
            stdout_truncated: r.stdout_truncated,
            stderr_truncated: r.stderr_truncated,
        }),
    }
}

fn record_end(d: &Daemon, id: &SandboxId, number: u64, result: &ExecResult) {
    let state = serde_json::to_value(result.status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let _ = d
        .db()
        .end_exec(id.as_str(), number, &state, result.exit_code, now_secs());
}

/// `GET .../execs/{eid}`.
pub fn get(d: &Daemon, id: &SandboxId, number: u64) -> Result<Exec> {
    let result = exec::poll(&d.home, id, number)?;
    if let Some(result) = &result {
        record_end(d, id, number, result);
    }
    Ok(view(id, number, result.as_ref()))
}

/// Bytes as the API carries them.
pub fn data(bytes: &[u8]) -> Data {
    match std::str::from_utf8(bytes) {
        Ok(text) => Data::Utf8(text.to_owned()),
        Err(_) => Data::Base64(base64::encode(bytes)),
    }
}

/// The first `max` bytes of `path` from `offset`, and the offset after
/// them. A file that does not exist yet is empty.
fn read_from(path: &Path, offset: u64, max: u64) -> std::io::Result<(Vec<u8>, u64)> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), offset)),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    if offset >= len {
        return Ok((Vec::new(), offset));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(max.min(len - offset)).read_to_end(&mut bytes)?;
    let next = offset + bytes.len() as u64;
    Ok((bytes, next))
}

/// One stream from `offset`.
fn chunk(path: &Path, offset: u64, max: u64, ends: bool) -> Result<Chunk> {
    if ends {
        let window = output::read_window(path, offset, max as usize)?;
        Ok(Chunk {
            offset,
            head: data(&window.head),
            omitted: window.omitted,
            tail: data(&window.tail),
            next: window.end,
        })
    } else {
        let (bytes, next) = read_from(path, offset, max)?;
        Ok(Chunk {
            offset,
            head: data(&bytes),
            omitted: 0,
            tail: Data::Utf8(String::new()),
            next,
        })
    }
}

fn is_empty(chunk: &Chunk) -> bool {
    chunk.next == chunk.offset
}

/// `GET .../execs/{eid}/output`. With nothing new and the exec still
/// running, holds the request up to `wait_ms`. `until_end` waits for the
/// end only, as `run` does, and not for the first output.
pub fn output(
    d: &Daemon,
    id: &SandboxId,
    number: u64,
    query: &OutputQuery,
    until_end: bool,
) -> Result<Output> {
    let wait = Duration::from_millis(query.wait_ms.unwrap_or(0).min(MAX_WAIT_MS));
    let max = query
        .max_bytes
        .unwrap_or(OUTPUT_MAX_BYTES)
        .clamp(1, OUTPUT_LIMIT_BYTES);
    let ends = query.ends.unwrap_or(false);
    let deadline = Instant::now() + wait;
    let paths = d.home.sandbox(id).exec(number);
    loop {
        // The result before the output: the supervisor has written all of
        // the output by the time a result exists.
        let result = if until_end {
            exec::wait(&d.home, id, number, Some(deadline))?
        } else {
            exec::poll(&d.home, id, number)?
        };
        let stdout = chunk(&paths.stdout(), query.stdout.unwrap_or(0), max, ends)?;
        let stderr = chunk(&paths.stderr(), query.stderr.unwrap_or(0), max, ends)?;
        let fresh = !is_empty(&stdout) || !is_empty(&stderr);
        if result.is_some() || (fresh && !until_end) || Instant::now() >= deadline {
            if let Some(result) = &result {
                record_end(d, id, number, result);
            }
            return Ok(Output {
                exec: view(id, number, result.as_ref()),
                stdout,
                stderr,
            });
        }
        thread::sleep(LOOK_EVERY.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// `POST .../execs/{eid}/signal`.
pub fn signal(d: &Daemon, id: &SandboxId, number: u64, signal: Option<&str>) -> Result<Signalled> {
    match signal {
        None | Some("TERM") | Some("SIGTERM") => {}
        Some(other) => {
            return Err(coded(
                Code::NotSupported,
                format!(
                    "only TERM, followed by KILL after a grace period, is supported, not {other:?}"
                ),
            ));
        }
    }
    // A finished exec, or a stopped sandbox, ends nothing.
    if exec::poll(&d.home, id, number)?.is_some() {
        return Ok(Signalled {
            ended: false,
            pending: false,
        });
    }
    let reply = exec::kill_reply(&d.home, id, Some(number));
    match reply {
        Ok(reply) => Ok(Signalled {
            ended: reply.ended.contains(&number),
            pending: reply.pending.contains(&number),
        }),
        Err(err) if crate::error::code_of(&err) == Code::NotFound => Ok(Signalled {
            ended: false,
            pending: false,
        }),
        Err(err) => Err(err),
    }
}

/// `GET .../execs`: the running ones, or every one the sandbox keeps.
pub fn list(d: &Daemon, id: &SandboxId, running_only: bool) -> Result<Vec<Exec>> {
    let running = exec::running(&d.home, id)?;
    if running_only {
        return Ok(running.iter().map(|n| view(id, *n, None)).collect());
    }
    let mut numbers = exec::numbers(&d.home.sandbox(id))?;
    numbers.sort_unstable();
    numbers
        .into_iter()
        .map(|n| {
            let result = if running.contains(&n) {
                None
            } else {
                exec::poll(&d.home, id, n)?
            };
            Ok(view(id, n, result.as_ref()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn a_start_request_gets_the_defaults_and_the_environment_after_them() {
        let request = request_of(&StartExec {
            argv: vec!["ls".to_owned()],
            env: BTreeMap::from([("HOME".to_owned(), "/tmp".to_owned())]),
            ..StartExec::default()
        })
        .unwrap();
        let command = &request.commands[0];
        assert_eq!(command.cwd, exec::DEFAULT_CWD);
        assert_eq!(command.env, ["HOME=/tmp"]);
        assert_eq!(command.user, exec::DEFAULT_USER);
        assert_eq!(command.timeout_secs, exec::DEFAULT_TIMEOUT_SECS);
    }

    #[test]
    fn stdin_and_a_terminal_are_not_supported_and_a_bad_command_is_invalid() {
        let err = request_of(&StartExec {
            argv: vec!["sh".to_owned()],
            tty: true,
            ..StartExec::default()
        })
        .unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::NotSupported);
        let err = request_of(&StartExec::default()).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::InvalidArgument);
    }

    #[test]
    fn output_is_read_from_an_offset_whole_or_by_its_ends() {
        let tmp = crate::testing::TempDir::new("exec-chunk");
        let path = tmp.path().join("stdout");
        std::fs::write(&path, b"0123456789").unwrap();
        let first = chunk(&path, 2, 3, false).unwrap();
        assert_eq!((first.head, first.next), (Data::Utf8("234".into()), 5));
        let ends = chunk(&path, 0, 4, true).unwrap();
        assert_eq!(
            (ends.head, ends.omitted, ends.tail, ends.next),
            (Data::Utf8("01".into()), 6, Data::Utf8("89".into()), 10)
        );
        let none = chunk(&tmp.path().join("missing"), 0, 4, false).unwrap();
        assert!(is_empty(&none));
        let past = chunk(&path, 10, 4, false).unwrap();
        assert!(is_empty(&past) && past.next == 10);
    }

    #[test]
    fn bytes_that_are_not_text_travel_as_base64() {
        assert_eq!(data(b"hi"), Data::Utf8("hi".into()));
        assert_eq!(data(&[0xff, 0x00]), Data::Base64("/wA=".into()));
    }
}
