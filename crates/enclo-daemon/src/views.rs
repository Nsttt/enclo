//! The API's bodies as the types the CLI and the MCP tools were written
//! against: a [`Sandbox`] as a `store::Info`, an exec's output as an
//! `exec::Progress`, and the reverse for a command.
//!
//! The clients print what they always printed, so a `--json` document or a
//! tool result does not change shape because its data now comes over the
//! API. Every conversion here is lossless for what those types hold.
//!
//! What this file leaves out: anything that talks to the daemon. That is
//! the client's, in `enclo_api::client`.

use anyhow::{Result, anyhow};
use enclo_api::types::{
    Chunk, Data, EndedBy as ApiEndedBy, Exec, ExecState, Sandbox, SandboxState, StartExec,
};

use crate::base64;
use crate::exec::{CommandSpec, EndedBy, ExecResult, Offsets, Progress, Status};
use crate::output::Window;
use crate::service::sandboxes::{MADE_BY, parse_rfc3339};
use crate::store::{Info, Meta, State};
use crate::vm;

/// What the store calls the state of a sandbox in the API's words.
pub fn state_of(state: SandboxState) -> State {
    match state {
        SandboxState::Creating | SandboxState::Starting => State::Starting,
        SandboxState::Running => State::Running,
        SandboxState::Stopping => State::Stopping,
        SandboxState::Stopped | SandboxState::Failed => State::Stopped,
        SandboxState::Removing | SandboxState::Busy => State::Busy,
    }
}

/// A sandbox as its `meta.json` has it.
pub fn meta_of(sandbox: &Sandbox) -> Meta {
    Meta {
        id: sandbox.id.clone(),
        created: sandbox.created_at.clone(),
        cpus: sandbox.resources.cpus,
        memory_mib: sandbox.resources.memory_mib,
        network: sandbox.network.policy != "none",
        policy: Some(sandbox.network.policy.clone()),
        image: (sandbox.image != crate::images::BUNDLED_NAME).then(|| sandbox.image.clone()),
        root_image: None,
        image_env: Vec::new(),
        forked_from: sandbox.forked_from.clone(),
        label: sandbox.labels.get(MADE_BY).cloned(),
        idle_timeout_secs: Some(sandbox.idle_timeout_secs),
        name: sandbox.name.clone(),
    }
}

/// A sandbox as `enclo ls` lists it. `current` is the id the client's
/// `current` names.
pub fn info_of(sandbox: &Sandbox, current: Option<&str>) -> Info {
    let state = state_of(sandbox.state);
    let used = sandbox.last_used_at.as_deref().and_then(parse_rfc3339);
    let made = parse_rfc3339(&sandbox.created_at).unwrap_or(0);
    Info {
        meta: meta_of(sandbox),
        last_used: sandbox.last_used_at.clone(),
        disk_bytes: sandbox.disk_bytes,
        disk_size_bytes: sandbox.resources.disk_mib * 1024 * 1024,
        running: matches!(state, State::Starting | State::Running | State::Stopping),
        state,
        commands: sandbox.running_execs as usize,
        current: current == Some(sandbox.id.as_str()),
        active_secs: used.unwrap_or(made).max(0) as u64,
    }
}

/// The bytes of a [`Data`].
pub fn bytes_of(data: &Data) -> Result<Vec<u8>> {
    match data {
        Data::Utf8(text) => Ok(text.as_bytes().to_vec()),
        Data::Base64(text) => {
            base64::decode(text.as_bytes()).map_err(|e| anyhow!("the daemon sent bad base64: {e}"))
        }
    }
}

/// A stretch of output as the store reads one.
pub fn window_of(chunk: &Chunk) -> Result<Window> {
    Ok(Window {
        head: bytes_of(&chunk.head)?,
        tail: bytes_of(&chunk.tail)?,
        omitted: chunk.omitted,
        end: chunk.next,
    })
}

/// How an exec ended, as its `result.json` has it. `None` while it runs.
pub fn result_of(exec: &Exec) -> Option<ExecResult> {
    let r = exec.result.as_ref()?;
    let status = match exec.state {
        ExecState::Running | ExecState::Exited => Status::Exited,
        ExecState::Signaled => Status::Signaled,
        ExecState::TimedOut => Status::TimedOut,
        ExecState::NotRun => Status::NotRun,
        ExecState::SandboxStopped => Status::SandboxStopped,
        ExecState::Failed => Status::Failed,
    };
    Some(ExecResult {
        sandbox: exec.sandbox.clone(),
        exec: exec.id,
        status,
        exit_code: r.exit_code,
        signal: r.signal,
        timed_out: r.timed_out,
        error: r.error.clone(),
        duration_ms: r.duration_ms,
        boot_ms: r.boot_ms,
        total_ms: r.total_ms,
        stdout_bytes: r.stdout_bytes,
        stderr_bytes: r.stderr_bytes,
        stdout_truncated: r.stdout_truncated,
        stderr_truncated: r.stderr_truncated,
        commands: Vec::new(),
        error_code: r.error_code.clone(),
        ended_by: r.ended_by.map(|e| match e {
            ApiEndedBy::Timeout => EndedBy::Timeout,
            ApiEndedBy::Kill => EndedBy::Kill,
            ApiEndedBy::Shutdown => EndedBy::Shutdown,
        }),
    })
}

/// An exec's output as `exec::wait_with_output` returns it.
pub fn progress_of(output: &enclo_api::types::Output) -> Result<Progress> {
    let stdout = window_of(&output.stdout)?;
    let stderr = window_of(&output.stderr)?;
    Ok(Progress {
        result: result_of(&output.exec),
        next: Offsets {
            stdout: stdout.end,
            stderr: stderr.end,
        },
        stdout,
        stderr,
    })
}

/// A command as the API starts one. Its environment is the command's
/// entries in order, so a later one replaces an earlier one with its key.
pub fn start_of(command: &CommandSpec) -> StartExec {
    let mut env = std::collections::BTreeMap::new();
    for entry in &command.env {
        if let Some((key, value)) = entry.split_once('=') {
            env.insert(key.to_owned(), value.to_owned());
        }
    }
    StartExec {
        argv: command.argv.clone(),
        cwd: Some(command.cwd.clone()).filter(|cwd| !cwd.is_empty()),
        env,
        user: Some(command.user.clone()).filter(|user| !user.is_empty()),
        timeout_secs: Some(command.timeout_secs),
        stdin: false,
        tty: false,
    }
}

/// How a stop went, as `vm::shutdown` says it.
pub fn stopped_of(stopped: &enclo_api::types::Stopped) -> vm::Stopped {
    vm::Stopped {
        was_running: stopped.was_running,
        clean: stopped.clean,
        forced: stopped.forced,
        detail: stopped.detail.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use enclo_api::types::{ExecResult as ApiResult, NetworkInfo, ResourcesInfo};
    use std::collections::BTreeMap;

    fn sandbox() -> Sandbox {
        Sandbox {
            id: "sb_aaaaaaaa".into(),
            name: Some("dev".into()),
            state: SandboxState::Failed,
            reason: Some("host_restarted".into()),
            image: "wolfi".into(),
            network: NetworkInfo {
                policy: "none".into(),
            },
            resources: ResourcesInfo {
                cpus: 2,
                memory_mib: 2048,
                disk_mib: 64,
            },
            labels: BTreeMap::from([(MADE_BY.to_owned(), "mcp".to_owned())]),
            created_at: "2026-12-01T10:00:00Z".into(),
            last_used_at: None,
            ttl_secs: None,
            expires_at: None,
            idle_timeout_secs: 900,
            forked_from: None,
            running_execs: 0,
            disk_bytes: 5,
            shim_version: None,
        }
    }

    #[test]
    fn a_sandbox_reads_as_the_listing_the_cli_printed() {
        let info = info_of(&sandbox(), Some("sb_aaaaaaaa"));
        assert_eq!(info.state, State::Stopped);
        assert!(info.current && !info.running && !info.meta.network);
        assert_eq!(info.meta.label.as_deref(), Some("mcp"));
        assert_eq!(info.disk_size_bytes, 64 << 20);
        assert_eq!(
            info.active_secs as i64,
            parse_rfc3339("2026-12-01T10:00:00Z").unwrap()
        );
    }

    #[test]
    fn a_command_keeps_its_last_value_for_a_key() {
        let mut command = CommandSpec::argv(vec!["ls".into()]);
        command.env.push("HOME=/tmp".into());
        assert_eq!(start_of(&command).env["HOME"], "/tmp");
    }

    #[test]
    fn a_result_and_its_output_come_back_whole() {
        let exec = Exec {
            sandbox: "sb_aaaaaaaa".into(),
            id: 3,
            state: ExecState::TimedOut,
            result: Some(ApiResult {
                exit_code: 124,
                signal: None,
                timed_out: true,
                error: None,
                error_code: None,
                ended_by: Some(ApiEndedBy::Timeout),
                duration_ms: 1,
                boot_ms: None,
                total_ms: 2,
                stdout_bytes: 3,
                stderr_bytes: 0,
                stdout_truncated: false,
                stderr_truncated: false,
            }),
        };
        let result = result_of(&exec).unwrap();
        assert_eq!((result.status, result.exec), (Status::TimedOut, 3));
        assert_eq!(result.ended_by, Some(EndedBy::Timeout));
        let window = window_of(&Chunk {
            offset: 0,
            head: Data::Base64("/w==".into()),
            omitted: 4,
            tail: Data::Utf8("z".into()),
            next: 6,
        })
        .unwrap();
        assert_eq!(
            (window.head, window.tail, window.end),
            (vec![0xff], b"z".to_vec(), 6)
        );
    }
}
