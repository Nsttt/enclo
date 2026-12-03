//! `enclo-shim ctl <run_dir> ...`: a client of the control socket for a
//! person, or a script, that wants to drive a serving supervisor by hand.
//!
//! It prints every reply and event as one JSON line on stdout, except for
//! `stream`, whose stdout is the command's and whose JSON goes to stderr.
//! `exec`, `wait` and `stream` exit with the command's exit code once its
//! exit event came, the others with 0 when the supervisor said yes. A
//! refusal, or a supervisor that cannot be reached, is 1, and a command
//! line that does not parse is 2.
//!
//! The `enclo` command has a client of its own. This one exists so the
//! supervisor can be tried without it.

use std::env;
use std::io::{self, Read, Write};
use std::process::ExitCode;
use std::thread;

use enclo_ctl::signal;
use enclo_ctl::{
    CHANNEL_STDIN, CHANNEL_STDOUT, Command, DATA_CHUNK, Envelope, ExecRequest, Frame, KillRequest,
    Reason, Request, ShutdownRequest, StreamRequest, files, read_frame, write_data, write_json,
};
use enclo_sys::UnixStream;
use serde_json::Value;

const USAGE: &str = "usage: enclo-shim ctl <run_dir> status
       enclo-shim ctl <run_dir> exec [--timeout SECS] [--detach] -- ARGV...
       enclo-shim ctl <run_dir> wait EXEC
       enclo-shim ctl <run_dir> kill [EXEC] [--signal N] [--grace MS]
       enclo-shim ctl <run_dir> shutdown [--grace MS] [--reason REASON]
       enclo-shim ctl <run_dir> stream [--helper NAME] [--timeout SECS] -- ARGS...
       enclo-shim ctl <run_dir> freeze MS";

enum Failed {
    Usage(String),
    Other(String),
}

impl From<io::Error> for Failed {
    fn from(e: io::Error) -> Failed {
        Failed::Other(e.to_string())
    }
}

fn usage(why: impl Into<String>) -> Failed {
    Failed::Usage(why.into())
}

pub fn main(args: &[String]) -> ExitCode {
    match run(args) {
        Ok(code) => code,
        Err(Failed::Usage(why)) => {
            say!("enclo-shim ctl: {why}\n{USAGE}");
            ExitCode::from(2)
        }
        Err(Failed::Other(why)) => {
            say!("enclo-shim ctl: {why}");
            ExitCode::from(1)
        }
    }
}

/// The words before `--`, and the ones after it.
fn split_at_dashes(words: &[String]) -> (&[String], &[String]) {
    match words.iter().position(|w| w == "--") {
        Some(at) => (&words[..at], &words[at + 1..]),
        None => (words, &[]),
    }
}

/// The value of `--name VALUE` among `words`, parsed.
fn option<T: std::str::FromStr>(words: &[String], name: &str) -> Result<Option<T>, Failed> {
    match words.iter().position(|w| w == name) {
        None => Ok(None),
        Some(at) => words
            .get(at + 1)
            .and_then(|v| v.parse().ok())
            .map(Some)
            .ok_or_else(|| usage(format!("{name} needs a value"))),
    }
}

fn run(args: &[String]) -> Result<ExitCode, Failed> {
    let [run_dir, operation, rest @ ..] = args else {
        return Err(usage("a run directory and an operation are needed"));
    };
    let (options, argv) = split_at_dashes(rest);
    let request = match operation.as_str() {
        "status" => Request::Status {},
        "exec" => {
            if argv.is_empty() {
                return Err(usage("exec needs a command after --"));
            }
            Request::Exec(ExecRequest {
                commands: vec![Command {
                    argv: argv.to_vec(),
                    env: Vec::new(),
                    cwd: String::new(),
                    user: String::new(),
                    timeout_secs: option(options, "--timeout")?.unwrap_or(120),
                }],
                stop_on_failure: false,
                output_limit_bytes: None,
                kill_grace_ms: None,
            })
        }
        "wait" => Request::Wait {
            exec: options
                .first()
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| usage("wait needs an exec number"))?,
            block: true,
        },
        "kill" => Request::Kill(KillRequest {
            exec: options.first().and_then(|n| n.parse().ok()),
            signal: option(options, "--signal")?.unwrap_or(signal::TERM),
            grace_ms: option(options, "--grace")?.unwrap_or(5000),
        }),
        "shutdown" => {
            let reason = match option::<String>(options, "--reason")? {
                None => None,
                Some(word) => Some(
                    serde_json::from_value::<Reason>(Value::String(word.clone()))
                        .map_err(|_| usage(format!("there is no reason called {word:?}")))?,
                ),
            };
            Request::Shutdown(ShutdownRequest {
                grace_ms: option(options, "--grace")?.unwrap_or(5000),
                reason,
                if_idle: false,
            })
        }
        "stream" => {
            let helper: Option<String> = option(options, "--helper")?;
            if argv.is_empty() && helper.is_none() {
                return Err(usage("stream needs a command after --, or a helper"));
            }
            Request::Stream(StreamRequest {
                args: if helper.is_some() {
                    argv.to_vec()
                } else {
                    Vec::new()
                },
                argv: helper.is_none().then(|| argv.to_vec()),
                helper,
                timeout_secs: option(options, "--timeout")?,
            })
        }
        "freeze" => Request::Freeze {
            timeout_ms: options
                .first()
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| usage("freeze needs a number of milliseconds"))?,
        },
        other => return Err(usage(format!("there is no operation called {other:?}"))),
    };
    let detach = options.iter().any(|w| w == "--detach");

    // By its name from inside the directory: a run directory can be deeper
    // than a socket's address can name.
    env::set_current_dir(run_dir).map_err(|e| Failed::Other(format!("entering {run_dir}: {e}")))?;
    let mut conn = UnixStream::connect(files::CTL_SOCKET)
        .map_err(|e| Failed::Other(format!("connecting to {run_dir}/ctl.sock: {e}")))?;
    let is_stream = matches!(request, Request::Stream(_));
    let is_freeze = matches!(request, Request::Freeze { .. });
    let follows = matches!(request, Request::Exec(_) | Request::Wait { .. }) && !detach;
    write_json(&mut conn, &Envelope::new(request))?;

    let reply = next_json(&mut conn)?;
    print(&reply, is_stream);
    if reply.get("ok") != Some(&Value::Bool(true)) {
        return Ok(ExitCode::from(1));
    }
    if is_freeze {
        // Held until stdin ends.
        io::copy(&mut io::stdin().lock(), &mut io::sink())?;
        write_json(&mut conn, &Envelope::new(Request::Thaw {}))?;
        print(&next_json(&mut conn)?, false);
        return Ok(ExitCode::SUCCESS);
    }
    if is_stream {
        return stream(conn);
    }
    if follows && reply.get("running") != Some(&Value::Bool(false)) {
        let event = next_json(&mut conn)?;
        print(&event, false);
        return Ok(exit_code_of(&event));
    }
    Ok(ExitCode::SUCCESS)
}

fn next_json(conn: &mut UnixStream) -> Result<Value, Failed> {
    loop {
        match read_frame(conn)? {
            Frame::Json(value) => return Ok(value),
            Frame::Data { .. } => {}
            Frame::Eof => return Err(Failed::Other("the supervisor closed the connection".into())),
        }
    }
}

fn print(value: &Value, on_stderr: bool) {
    if on_stderr {
        say!("{value}");
    } else {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{value}");
        let _ = out.flush();
    }
}

fn exit_code_of(event: &Value) -> ExitCode {
    let code = event["result"]["exit_code"].as_i64().unwrap_or(1);
    ExitCode::from(code.clamp(0, 255) as u8)
}

/// Copies stdin to the stream's channel 0 and its channel 1 to stdout,
/// until the exit event.
fn stream(mut conn: UnixStream) -> Result<ExitCode, Failed> {
    let mut sender = conn.try_clone()?;
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = vec![0u8; DATA_CHUNK];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if write_data(&mut sender, CHANNEL_STDIN, &buf[..n]).is_err() {
                        return;
                    }
                }
            }
        }
        // Nothing more will be sent, and saying so the way most clients do
        // keeps the supervisor honest about telling it from a hang up. Not
        // on Windows, where a socket shut for sending is a hang up: see
        // `enclo_sys::sock::hung_up`. The empty frame says it there.
        if write_data(&mut sender, CHANNEL_STDIN, &[]).is_ok() && cfg!(unix) {
            let _ = sender.shutdown(std::net::Shutdown::Write);
        }
    });
    let mut stdout = io::stdout().lock();
    loop {
        match read_frame(&mut conn)? {
            Frame::Data {
                channel: CHANNEL_STDOUT,
                bytes,
            } => stdout.write_all(&bytes)?,
            Frame::Data { .. } => {}
            Frame::Json(event) => {
                stdout.flush()?;
                print(&event, true);
                return Ok(exit_code_of(&event));
            }
            Frame::Eof => {
                stdout.flush()?;
                return Err(Failed::Other(
                    "the supervisor closed the connection before the exit".into(),
                ));
            }
        }
    }
}
