//! `enclo-shim`: one host process per sandbox.
//!
//! Milestone 0 scope: this is the spike from the roadmap. It boots one VM
//! from three block devices, runs the spec's commands through the agent,
//! powers the guest off, and exits. There is no daemon, no control socket, no
//! confinement, and no policy beyond the egress mode. It exists to answer the
//! roadmap's questions about libkrun, and it writes its measurements to
//! `report.json` in the run directory.
//!
//! The `enclo` command builds on `run`: it writes a spec with one command,
//! names files for that command's output, and reads the report to learn how
//! the command ended. The report says for each command whether it exited,
//! was killed by a signal, timed out or never ran.
//!
//! Two subcommands, because of how libkrun ends a process:
//!
//! - `enclo-shim vm <spec>` is the real shim. It links libkrun, owns the
//!   network stack and the agent link, and becomes the VM. libkrun ends it
//!   with `_exit` when the guest stops, with status 0 whatever happened
//!   inside the guest, so its exit status says nothing.
//! - `enclo-shim run <spec>` starts `vm` as a child and judges the outcome
//!   from the report the child leaves behind. It stands in for the daemon,
//!   which will learn a sandbox's fate over the control socket the same way.
//!
//! `run` exits with 0 when every command succeeded, 1 when one did not or
//! the shim itself failed, 2 for a usage error, and 3 when the guest shut
//! down or restarted by itself before the run was over. The last is the
//! guest's doing and not a fault of the shim, so a caller can tell them apart.

mod console;
mod session;
mod spec;
mod vm;

use std::env;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Instant;

use anyhow::{Context, Result, bail};

use crate::spec::Spec;

/// File names inside the run directory.
pub const AGENT_SOCKET: &str = "agent.sock";
/// The end of what the guest wrote to its console. Bounded: see `console.rs`.
pub const CONSOLE_LOG: &str = "console.log";
/// The named pipe libkrun writes the console to.
pub const CONSOLE_PIPE: &str = "console.pipe";
pub const REPORT: &str = "report.json";

pub const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
/// The guest stopped by itself before the run was over.
const EXIT_GUEST_STOPPED: u8 = 3;

fn main() -> ExitCode {
    let start = Instant::now();
    let args: Vec<String> = env::args().collect();
    let result = match args.as_slice() {
        [_, command, spec] if command == "run" => supervise(Path::new(spec)),
        // On success this never returns: libkrun ends the process.
        [_, command, spec] if command == "vm" => {
            vm::run(start, Path::new(spec)).map(|never| match never {})
        }
        _ => {
            eprintln!("usage: enclo-shim run <spec.json>");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("enclo-shim: {err:#}");
            ExitCode::from(EXIT_FAILED)
        }
    }
}

/// Runs the VM in a child process and decides whether the run succeeded.
fn supervise(spec_path: &Path) -> Result<()> {
    let spec = Spec::load(spec_path)?;
    let report_path = spec.run_dir.join(REPORT);
    let console_path = spec.run_dir.join(CONSOLE_LOG);

    // The report is the child's verdict, so one from an earlier run must not
    // survive into this one.
    match fs::remove_file(&report_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("removing the previous report"),
    }

    let exe = env::current_exe().context("locating this executable")?;
    let status = Command::new(exe)
        .arg("vm")
        .arg(spec_path)
        .status()
        .context("starting the VM process")?;

    let verdict = fs::read_to_string(&report_path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|report| report["result"].as_str().map(str::to_owned));

    match (verdict.as_deref(), status.success()) {
        (Some("ok"), true) => Ok(()),
        (Some("ok"), false) => {
            bail!("the commands succeeded but the VM process ended with {status}")
        }
        (Some(_), _) => bail!("a command failed, see the output above"),
        // The child already printed what went wrong.
        (None, false) => bail!("the VM process failed with {status}"),
        (None, true) => {
            // The guest stopped before the run finished. libkrun reports
            // that as a successful exit, so the missing report is the only
            // sign of it.
            print_console_tail(&console_path);
            eprintln!("enclo-shim: the guest stopped before the run finished");
            std::process::exit(i32::from(EXIT_GUEST_STOPPED));
        }
    }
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
    eprintln!("enclo-shim: last lines of the guest console:");
    for line in lines {
        eprintln!("  {line}");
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
