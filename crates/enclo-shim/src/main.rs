//! `enclo-shim`: the host side of one sandbox, as two processes.
//!
//! It boots one VM from three block devices and runs commands in it through
//! the agent. There is no daemon: each sandbox that is up has its own pair
//! of processes, and nothing listens anywhere but on two Unix sockets in
//! the sandbox's own directory.
//!
//! The subcommands, two of them because of how libkrun ends a process:
//!
//! - `enclo-shim serve [--lock-fd N] <spec>` is the supervisor of a sandbox
//!   that stays up. It owns the agent socket and the session on it, the
//!   network stack and the console, starts `vm` as its child, takes
//!   commands over `ctl.sock` and runs them side by side, and shuts the VM
//!   down when it is told to or has been idle too long. This is what the
//!   `enclo` command starts.
//! - `enclo-shim run <spec>` is the same supervisor for one run: it boots,
//!   runs the spec's commands in order, powers off and writes `report.json`
//!   in the run directory. The tests and the benchmarks use it.
//! - `enclo-shim vm <spec>` links libkrun and becomes the VM, and holds
//!   nothing else. libkrun ends it with `_exit` when the guest stops, with
//!   status 0 whatever happened inside the guest, so its exit status says
//!   little. Only the supervisor starts it: see `vm.rs`.
//! - `enclo-shim ctl <run_dir> ...` talks to a serving supervisor by hand.
//!   See `client.rs`.
//!
//! `run` exits with 0 when every command succeeded, 1 when one did not or
//! the shim itself failed, 2 for a usage error, and 3 when the guest shut
//! down or restarted by itself before the run was over. The last is the
//! guest's doing and not a fault of the shim, so a caller can tell them apart.
//!
//! SIGTERM, SIGINT and SIGHUP to `run` end the run in order: the command in
//! progress is ended, the guest unmounts its disk and powers off, and the
//! report is written. If `run` is killed outright, the guest sees its
//! connection close and unmounts by itself, and the VM process is gone
//! within seconds.

/// Writes one line to stderr, and carries on when the write fails.
///
/// `eprintln!` panics when it cannot write, which is what happens once the
/// terminal the shim was started from has hung up, or the reader of the
/// pipe its stderr goes to has died. The supervisor turns every panic into
/// an abort, so one lost line would lose the run: the commands after it,
/// the power-off and the report. What the shim says is for a reader, and a
/// run whose reader is gone still has to end properly. Every message of
/// this crate goes through here, and not through `eprintln!`.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod client;
mod console;
mod ctl;
mod jobs;
mod mux;
mod seatbelt;
mod session;
mod spec;
mod state;
mod supervisor;
mod timers;
mod vm;

use std::env;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use crate::supervisor::{Deadlines, VmLauncher};

/// File names inside the run directory.
pub const AGENT_SOCKET: &str = "agent.sock";
/// The end of what the guest wrote to its console. Bounded: see `console.rs`.
pub const CONSOLE_LOG: &str = "console.log";
/// The named pipe libkrun writes the console to.
pub const CONSOLE_PIPE: &str = "console.pipe";
/// When the VM process handed itself to libkrun: nanoseconds since the Unix
/// epoch, in decimal. Written by that process for the supervisor's report.
pub const ENTER_MARK: &str = "enter.mark";
pub const REPORT: &str = "report.json";

const USAGE: &str = "usage: enclo-shim run <spec.json>
       enclo-shim serve [--lock-fd N] <spec.json>
       enclo-shim ctl <run_dir> status | exec [--timeout SECS] [--detach] -- ARGV...
                      | wait EXEC | kill [EXEC] | shutdown [--grace MS]
                      | stream [--helper NAME] -- ARGS... | freeze MS";

const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
/// The guest stopped by itself before the run was over.
pub const EXIT_GUEST_STOPPED: u8 = 3;

fn main() -> ExitCode {
    let start = Instant::now();
    let args: Vec<String> = env::args().collect();
    let result = match args.as_slice() {
        [_, command, spec] if command == "run" => {
            VmLauncher::this_executable().and_then(|launcher| {
                supervisor::one_shot(start, Path::new(spec), &launcher, &Deadlines::default())
            })
        }
        [_, command, rest @ ..] if command == "serve" => {
            let (lock_fd, spec) = match rest {
                [spec] => (None, spec),
                [flag, fd, spec] if flag == "--lock-fd" => match lock_fd(fd) {
                    Some(fd) => (Some(fd), spec),
                    None => {
                        say!("enclo-shim serve: --lock-fd takes a descriptor number\n{USAGE}");
                        return ExitCode::from(EXIT_USAGE);
                    }
                },
                _ => {
                    say!("{USAGE}");
                    return ExitCode::from(EXIT_USAGE);
                }
            };
            VmLauncher::this_executable().and_then(|launcher| {
                supervisor::serve(
                    start,
                    Path::new(spec),
                    lock_fd,
                    &launcher,
                    &Deadlines::default(),
                )
            })
        }
        [_, command, rest @ ..] if command == "ctl" => return client::main(rest),
        [_, command, spec] if command == "vm" => match vm::Inherited::from_env() {
            // On success this never returns: libkrun ends the process.
            Ok(inherited) => vm::run(Path::new(spec), inherited, Deadlines::default().orphan)
                .map(|never| match never {}),
            Err(usage) => {
                say!("{usage}");
                return ExitCode::from(EXIT_USAGE);
            }
        },
        _ => {
            say!("{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match result {
        Ok(code) => code,
        Err(err) => {
            say!("enclo-shim: {err:#}");
            ExitCode::from(EXIT_FAILED)
        }
    }
}

/// The descriptor `--lock-fd` names. Windows passes none: see
/// `supervisor::windows::adopt_lock`.
#[cfg(unix)]
fn lock_fd(value: &str) -> Option<enclo_sys::fs::RawFile> {
    value.parse().ok()
}

#[cfg(windows)]
fn lock_fd(_: &str) -> Option<enclo_sys::fs::RawFile> {
    None
}

/// How much of the console log a failure report reads, and shows.
const CONSOLE_TAIL_BYTES: u64 = 16 * 1024;
const CONSOLE_TAIL_LINES: usize = 30;
const CONSOLE_LINE_CHARS: usize = 200;

/// The last lines of the guest console, made safe to print.
///
/// The guest writes this file and can make it any size and put anything in
/// it. So only a fixed amount is read from the end, long lines are cut, and
/// control characters are dropped, since they could otherwise drive the
/// terminal of whoever is reading the error.
fn console_tail(path: &Path) -> Vec<String> {
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(CONSOLE_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut tail = Vec::new();
    if file
        .take(CONSOLE_TAIL_BYTES)
        .read_to_end(&mut tail)
        .is_err()
    {
        return Vec::new();
    }

    let text = String::from_utf8_lossy(&tail);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        // The read began in the middle of a line.
        lines.remove(0);
    }
    lines[lines.len().saturating_sub(CONSOLE_TAIL_LINES)..]
        .iter()
        .map(|line| {
            line.chars()
                .filter(|c| !c.is_control())
                .take(CONSOLE_LINE_CHARS)
                .collect::<String>()
        })
        .filter(|line| !line.is_empty())
        .collect()
}

/// Shows the end of the guest console, which is where a boot failure explains
/// itself.
pub fn print_console_tail(path: &Path) {
    let lines = console_tail(path);
    if lines.is_empty() {
        return;
    }
    say!("enclo-shim: last lines of the guest console:");
    for line in lines {
        say!("  {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, content: &[u8]) -> std::path::PathBuf {
        let path = env::temp_dir().join(format!("enclo-console-{name}-{}", std::process::id()));
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn a_short_console_is_shown_whole() {
        let path = temp_file("short", b"first\nsecond\n");
        assert_eq!(console_tail(&path), ["first", "second"]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_missing_console_shows_nothing() {
        assert!(console_tail(Path::new("/nonexistent/console.log")).is_empty());
    }

    #[test]
    fn only_the_end_of_a_huge_console_is_read() {
        // Far more than the tail, in lines of a known shape.
        let mut content = Vec::new();
        for i in 0..200_000 {
            content.extend_from_slice(format!("line {i}\n").as_bytes());
        }
        let path = temp_file("huge", &content);
        let lines = console_tail(&path);
        fs::remove_file(path).unwrap();

        assert_eq!(lines.len(), CONSOLE_TAIL_LINES);
        assert_eq!(lines.last().unwrap(), "line 199999");
        assert_eq!(lines[0], "line 199970");
    }

    #[test]
    fn one_endless_line_is_cut_not_loaded() {
        let path = temp_file("endless", &vec![b'x'; 5 * 1024 * 1024]);
        let lines = console_tail(&path);
        fs::remove_file(path).unwrap();
        // The only line starts before the part that was read, so it is
        // dropped as a fragment. Nothing is shown, and nothing large is held.
        assert!(lines.iter().all(|line| line.len() <= CONSOLE_LINE_CHARS));
        assert!(lines.len() <= 1);
    }

    #[test]
    fn control_characters_do_not_reach_the_terminal() {
        let path = temp_file("escape", b"\x1b[2J\x1b]0;owned\x07boot failed\r\n");
        assert_eq!(console_tail(&path), ["[2J]0;ownedboot failed"]);
        fs::remove_file(path).unwrap();
    }
}
