//! The command line: argument parsing and the subcommands.
//!
//! Arguments are parsed by hand, as `enclo-shim` does, into an
//! [`Invocation`] that holds exactly what was asked. Parsing touches nothing
//! on disk, so it is tested without a home directory. Each subcommand is then
//! a short function over the library: `store` for `new`, `ls` and `rm`,
//! `exec` for `exec` and `run`, `doctor` for `doctor`.
//!
//! Exit statuses. `exec` and `run` exit with the command's own status, 124
//! when it timed out, and 125 whenever enclo itself failed, a bad argument
//! included, so a caller can always tell the command's failure from enclo's.
//! The other subcommands exit with 1 on failure and 2 on a usage error.
//!
//! What this file leaves out: `mcp` and `setup` hand their arguments to
//! their own files untouched, and the hidden `_exec` subcommand is only the
//! doorway to `exec::run_detached`.

use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde_json::json;

use crate::doctor;
use crate::exec::{self, CommandSpec, ExecResult, Followed, Offsets, Request, Status};
use crate::home::{Dist, Home};
use crate::id::SandboxId;
use crate::mcp;
use crate::setup;
use crate::store::{self, CreateOptions};

const USAGE: &str = "\
enclo: sandboxes for agent harnesses. Each command boots a microVM on the
sandbox's own disk, so files persist between commands and processes do not.

usage:
  enclo new [--cpus N] [--memory MIB] [--from ID] [--no-network] [--json]
  enclo exec ID [--timeout SECS] [--cwd DIR] [--env K=V]... [--json] COMMAND
  enclo run [--cpus N] [--memory MIB] [--no-network] [--timeout SECS] COMMAND
  enclo ls [--json]
  enclo rm ID... | --all [--force]
  enclo doctor
  enclo setup [claude-code|codex] [--print] [--remove]
  enclo mcp
  enclo version | help

ID is a sandbox id such as sb_k3m9x2pq, or `current` for the last one made.
COMMAND is one argument, run as `sh -c COMMAND`, or an argv after `--`:
  enclo exec current \"apk add git && git --version\"
  enclo exec current -- ls -la /root
exec and run exit with the command's status, 124 if it timed out, and 125
if enclo failed or the sandbox shut itself down. run makes a sandbox, runs
COMMAND and removes it. A sandbox gets at most the host's cores as vCPUs
and half its memory, and 2 vCPUs and 2048 MiB when it asks for no size.
ENCLO_CPUS and ENCLO_MEMORY_MIB, set in the environment, change those two.
Sandboxes live under $ENCLO_HOME, which defaults to ~/.enclo.
";

const EXIT_FAILURE: u8 = 1;
const EXIT_USAGE: u8 = 2;
/// `exec::EXIT_FAILED` as a process status.
const EXIT_ENCLO_FAILED: u8 = exec::EXIT_FAILED as u8;

/// A command for the guest, as it was typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandLine {
    /// One argument: a line for `sh -c`.
    Shell(String),
    /// What followed `--`: an argument vector, run as it is.
    Argv(Vec<String>),
}

/// What one run of `enclo` was asked to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invocation {
    New {
        cpus: Option<u8>,
        memory_mib: Option<u32>,
        from: Option<String>,
        no_network: bool,
        json: bool,
    },
    Exec {
        /// An id or `current`, not yet checked.
        target: String,
        command: CommandLine,
        timeout_secs: Option<u64>,
        cwd: Option<String>,
        env: Vec<String>,
        json: bool,
    },
    Run {
        cpus: Option<u8>,
        memory_mib: Option<u32>,
        no_network: bool,
        timeout_secs: Option<u64>,
        command: CommandLine,
    },
    Ls {
        json: bool,
    },
    Rm {
        targets: Vec<String>,
        all: bool,
        force: bool,
    },
    Doctor,
    Setup(Vec<String>),
    Mcp(Vec<String>),
    Version,
    Help,
    /// The hidden `_exec`: run exec `number` of a sandbox, holding the lock
    /// inherited as descriptor `lock_fd`.
    Runner {
        id: String,
        number: u64,
        lock_fd: i32,
    },
}

/// The options and arguments of one subcommand, sorted but not interpreted.
#[derive(Debug, Default)]
struct Scan {
    values: Vec<(&'static str, String)>,
    switches: Vec<&'static str>,
    positional: Vec<String>,
    /// Everything after a `--`, if there was one.
    rest: Option<Vec<String>>,
}

impl Scan {
    fn switch(&self, name: &str) -> bool {
        self.switches.contains(&name)
    }

    /// The last value given for an option that is meant to appear once.
    fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    fn all(&self, name: &str) -> Vec<String> {
        self.values
            .iter()
            .filter(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
            .collect()
    }

    fn number<T: std::str::FromStr>(&self, name: &str, what: &str) -> Result<Option<T>, String> {
        match self.value(name) {
            None => Ok(None),
            Some(text) => text
                .parse()
                .map(Some)
                .map_err(|_| format!("--{name} needs {what}, got {text:?}")),
        }
    }
}

/// Sorts a subcommand's arguments. `valued` options take a value, either as
/// the next argument or after an `=`. `switches` take none. Options may come
/// before, between or after the other arguments, up to a `--`.
fn scan(
    command: &str,
    args: &[String],
    valued: &[&'static str],
    switches: &[&'static str],
) -> Result<Scan, String> {
    let mut scan = Scan::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            scan.rest = Some(args.cloned().collect());
            break;
        }
        let Some(option) = arg.strip_prefix("--") else {
            if arg.len() > 1 && arg.starts_with('-') {
                return Err(format!(
                    "`enclo {command}` has no option {arg}. If it belongs to the command to \
                     run, put `--` before that command"
                ));
            }
            scan.positional.push(arg.clone());
            continue;
        };
        let (name, inline) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (option, None),
        };
        if let Some(known) = valued.iter().find(|v| **v == name) {
            let value = match inline {
                Some(value) => value.to_owned(),
                None => match args.next() {
                    Some(value) => value.clone(),
                    None => return Err(format!("--{name} needs a value")),
                },
            };
            scan.values.push((known, value));
        } else if let Some(known) = switches.iter().find(|s| **s == name) {
            if inline.is_some() {
                return Err(format!("--{name} takes no value"));
            }
            scan.switches.push(known);
        } else {
            return Err(format!("`enclo {command}` has no option --{name}"));
        }
    }
    Ok(scan)
}

/// Reads the command to run out of what was left after the options.
/// `leading` is how many arguments come before it: one for `exec`, whose
/// first argument is the sandbox, and none for `run`.
fn command_line(command: &str, scan: &Scan, leading: usize) -> Result<CommandLine, String> {
    let given = scan.positional.len().saturating_sub(leading);
    let line = match (given, &scan.rest) {
        (0, Some(argv)) if !argv.is_empty() => CommandLine::Argv(argv.clone()),
        (1, None) => CommandLine::Shell(scan.positional[leading].clone()),
        (0, _) => return Err(format!("`enclo {command}` needs a command to run")),
        (_, Some(_)) => {
            return Err(format!(
                "`enclo {command}` takes the command either as one argument or after `--`, \
                 not both"
            ));
        }
        _ => {
            return Err(format!(
                "`enclo {command}` takes one command. Quote it as a single argument to run \
                 it with `sh -c`, or put `--` before an argument vector"
            ));
        }
    };
    let empty = match &line {
        CommandLine::Shell(line) => line.trim().is_empty(),
        CommandLine::Argv(argv) => argv[0].is_empty(),
    };
    if empty {
        return Err(format!("`enclo {command}` was given an empty command"));
    }
    Ok(line)
}

fn no_arguments(command: &str, scan: &Scan) -> Result<(), String> {
    match scan
        .positional
        .first()
        .or(scan.rest.iter().flatten().next())
    {
        Some(extra) => Err(format!(
            "`enclo {command}` takes no argument, got {extra:?}"
        )),
        None => Ok(()),
    }
}

/// Turns the arguments after the program name into an [`Invocation`].
pub fn parse(args: &[String]) -> Result<Invocation, String> {
    let Some((command, rest)) = args.split_first() else {
        return Err("no command given".to_owned());
    };
    match command.as_str() {
        "new" => {
            let scan = scan(
                "new",
                rest,
                &["cpus", "memory", "from"],
                &["no-network", "json"],
            )?;
            no_arguments("new", &scan)?;
            Ok(Invocation::New {
                cpus: scan.number("cpus", "a number of vCPUs")?,
                memory_mib: scan.number("memory", "a size in MiB")?,
                from: scan.value("from").map(str::to_owned),
                no_network: scan.switch("no-network"),
                json: scan.switch("json"),
            })
        }
        "exec" => {
            let scan = scan("exec", rest, &["timeout", "cwd", "env"], &["json"])?;
            let Some(target) = scan.positional.first().cloned() else {
                return Err(
                    "`enclo exec` needs a sandbox id, or `current`, and then a command".to_owned(),
                );
            };
            Ok(Invocation::Exec {
                target,
                command: command_line("exec", &scan, 1)?,
                timeout_secs: scan.number("timeout", "a number of seconds")?,
                cwd: scan.value("cwd").map(str::to_owned),
                env: scan.all("env"),
                json: scan.switch("json"),
            })
        }
        "run" => {
            let scan = scan("run", rest, &["cpus", "memory", "timeout"], &["no-network"])?;
            Ok(Invocation::Run {
                cpus: scan.number("cpus", "a number of vCPUs")?,
                memory_mib: scan.number("memory", "a size in MiB")?,
                no_network: scan.switch("no-network"),
                timeout_secs: scan.number("timeout", "a number of seconds")?,
                command: command_line("run", &scan, 0)?,
            })
        }
        "ls" | "list" => {
            let scan = scan("ls", rest, &[], &["json"])?;
            no_arguments("ls", &scan)?;
            Ok(Invocation::Ls {
                json: scan.switch("json"),
            })
        }
        "rm" | "remove" => {
            let scan = scan("rm", rest, &[], &["all", "force"])?;
            let all = scan.switch("all");
            let mut targets = scan.positional.clone();
            targets.extend(scan.rest.iter().flatten().cloned());
            match (all, targets.is_empty()) {
                (true, false) => {
                    return Err("`enclo rm` takes sandbox ids or --all, not both".to_owned());
                }
                (false, true) => {
                    return Err(
                        "`enclo rm` needs the ids of the sandboxes to remove, or --all".to_owned(),
                    );
                }
                _ => {}
            }
            Ok(Invocation::Rm {
                targets,
                all,
                force: scan.switch("force"),
            })
        }
        "doctor" => {
            no_arguments("doctor", &scan("doctor", rest, &[], &[])?)?;
            Ok(Invocation::Doctor)
        }
        "setup" => Ok(Invocation::Setup(rest.to_vec())),
        "mcp" => Ok(Invocation::Mcp(rest.to_vec())),
        "version" | "--version" | "-V" => Ok(Invocation::Version),
        "help" | "--help" | "-h" => Ok(Invocation::Help),
        exec::RUNNER_COMMAND => match rest {
            [id, number, lock_fd] => Ok(Invocation::Runner {
                id: id.clone(),
                number: exec::parse_number(number)
                    .ok_or_else(|| format!("{number:?} is not an exec number"))?,
                lock_fd: lock_fd
                    .parse()
                    .map_err(|_| format!("{lock_fd:?} is not a file descriptor"))?,
            }),
            _ => Err(format!(
                "`enclo {}` is started by enclo itself and takes an id, an exec number and \
                 a descriptor",
                exec::RUNNER_COMMAND
            )),
        },
        other => Err(format!("there is no `enclo {other}`")),
    }
}

/// Runs `enclo` with the arguments after the program name.
pub fn main(args: &[String]) -> ExitCode {
    // What a failure of enclo itself exits with, which depends on the
    // subcommand: see the top of the file.
    let promises_125 = matches!(args.first().map(String::as_str), Some("exec" | "run"));
    let failure = if promises_125 {
        EXIT_ENCLO_FAILED
    } else {
        EXIT_FAILURE
    };

    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(message) => {
            if args.is_empty() {
                eprint!("{USAGE}");
            } else {
                eprintln!("enclo: {message}\nRun `enclo help` for the usage.");
            }
            return ExitCode::from(if promises_125 {
                EXIT_ENCLO_FAILED
            } else {
                EXIT_USAGE
            });
        }
    };

    let outcome = match invocation {
        Invocation::Help => {
            print!("{USAGE}");
            Ok(0)
        }
        Invocation::Version => {
            println!("enclo {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Invocation::Setup(rest) => return setup::run(&rest),
        Invocation::Mcp(rest) => return mcp::run(&rest),
        Invocation::New {
            cpus,
            memory_mib,
            from,
            no_network,
            json,
        } => new(cpus, memory_mib, from, no_network, json),
        Invocation::Exec {
            target,
            command,
            timeout_secs,
            cwd,
            env,
            json,
        } => exec_in(&target, command, timeout_secs, cwd, env, json),
        Invocation::Run {
            cpus,
            memory_mib,
            no_network,
            timeout_secs,
            command,
        } => run(cpus, memory_mib, no_network, timeout_secs, command),
        Invocation::Ls { json } => ls(json),
        Invocation::Rm {
            targets,
            all,
            force,
        } => rm(&targets, all, force),
        Invocation::Doctor => doctor_command(),
        Invocation::Runner {
            id,
            number,
            lock_fd,
        } => runner(&id, number, lock_fd),
    };
    match outcome {
        Ok(status) => ExitCode::from(status),
        Err(err) => {
            eprintln!("enclo: {err:#}");
            ExitCode::from(failure)
        }
    }
}

fn new(
    cpus: Option<u8>,
    memory_mib: Option<u32>,
    from: Option<String>,
    no_network: bool,
    json: bool,
) -> Result<u8> {
    let home = Home::from_env()?;
    let dist = Dist::find(&home)?;
    let from = from.map(|text| store::resolve(&home, &text)).transpose()?;
    let options = CreateOptions {
        cpus,
        memory_mib,
        // Only an explicit flag overrides what a fork inherits.
        network: no_network.then_some(false),
        from,
        label: None,
        make_current: true,
    };
    let meta = store::create(&home, &dist, &options)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&meta)?);
    } else {
        // The id alone, so `id=$(enclo new)` works.
        println!("{}", meta.id);
    }
    Ok(0)
}

fn command_spec(
    line: CommandLine,
    timeout_secs: Option<u64>,
    cwd: Option<String>,
    env: Vec<String>,
) -> CommandSpec {
    let mut command = match line {
        CommandLine::Shell(line) => CommandSpec::shell(&line),
        CommandLine::Argv(argv) => CommandSpec::argv(argv),
    };
    if let Some(timeout_secs) = timeout_secs {
        command.timeout_secs = timeout_secs;
    }
    if let Some(cwd) = cwd {
        command.cwd = cwd;
    }
    // After the defaults, so `--env HOME=/tmp` replaces the default HOME.
    command.env.extend(env);
    command
}

fn exec_in(
    target: &str,
    line: CommandLine,
    timeout_secs: Option<u64>,
    cwd: Option<String>,
    env: Vec<String>,
    json: bool,
) -> Result<u8> {
    let command = command_spec(line, timeout_secs, cwd, env);
    let started = (|| -> Result<_> {
        let home = Home::from_env()?;
        let dist = Dist::find(&home)?;
        let id = store::resolve(&home, target)?;
        catch_signals();
        let number = exec::start(&home, &dist, &id, &Request::one(command.clone()))?;
        Ok((home, id, number))
    })();
    let (home, id, number) = match started {
        Ok(started) => started,
        Err(err) => {
            if json {
                // A caller that asked for JSON gets JSON, whatever happened.
                print_json(&json!({
                    "sandbox": null, "exec": null, "exit_code": exec::EXIT_FAILED,
                    "signal": null, "timed_out": false, "stdout": "", "stderr": "",
                    "duration_ms": 0, "stdout_truncated": false, "stderr_truncated": false,
                    "error": format!("{err:#}"),
                }));
            }
            return Err(err);
        }
    };
    if json {
        collect(&home, &id, number)
    } else {
        stream(&home, &id, number, command.timeout_secs)
    }
}

fn run(
    cpus: Option<u8>,
    memory_mib: Option<u32>,
    no_network: bool,
    timeout_secs: Option<u64>,
    line: CommandLine,
) -> Result<u8> {
    let home = Home::from_env()?;
    let dist = Dist::find(&home)?;
    let command = command_spec(line, timeout_secs, None, Vec::new());
    // Checked before the sandbox is made, so a bad timeout costs nothing.
    let request = Request::one(command.clone());
    request.check()?;
    let options = CreateOptions {
        cpus,
        memory_mib,
        network: no_network.then_some(false),
        label: Some("run".to_owned()),
        // A sandbox that is about to be removed should not become `current`.
        make_current: false,
        ..CreateOptions::default()
    };
    let meta = store::create(&home, &dist, &options)?;
    let id = SandboxId::parse(&meta.id)?;

    catch_signals();
    let outcome = exec::start(&home, &dist, &id, &request)
        .and_then(|number| stream(&home, &id, number, command.timeout_secs));
    if let Err(err) = store::remove(&home, &id, true) {
        eprintln!("enclo: the sandbox {id} was left behind: {err:#}");
    }
    outcome
}

/// Set by the signal handler. The loops that wait on a command check it.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// Which signal it was, for the exit status.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    // Storing to an atomic is all a signal handler may safely do here.
    SIGNAL.store(signal, Ordering::Relaxed);
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// Makes Ctrl-C, a hangup and a polite kill stop the command in the sandbox
/// instead of only ending this process. The command runs under a detached
/// runner, so without this it would go on until its timeout, holding the
/// sandbox's lock.
///
/// A signal that was already being ignored stays ignored. That is how
/// `nohup` asks a program to survive a hangup, and how a shell script keeps
/// Ctrl-C away from its background jobs.
fn catch_signals() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores to atomics, and putting back the
        // disposition that was there is always allowed.
        unsafe {
            if libc::signal(signal, handler) == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
    }
}

/// The exit status after a signal: 128 plus its number, as a shell reports
/// a process that a signal ended.
fn interrupted_status(id: &SandboxId) -> u8 {
    eprintln!("enclo: interrupted, the command in {id} was stopped");
    (128 + SIGNAL.load(Ordering::Relaxed)).clamp(129, 255) as u8
}

/// Follows a running exec on this process's stdout and stderr, then reports
/// what enclo has to add and returns the exit status.
fn stream(home: &Home, id: &SandboxId, number: u64, timeout_secs: u64) -> Result<u8> {
    let followed = {
        let mut out = io::stdout().lock();
        let mut err = io::stderr().lock();
        exec::follow(home, id, number, &mut out, &mut err, &INTERRUPTED)?
    };
    let result = match followed {
        Followed::Finished(result) => result,
        Followed::Interrupted => return Ok(interrupted_status(id)),
    };
    for (name, truncated, bytes) in [
        ("stdout", result.stdout_truncated, result.stdout_bytes),
        ("stderr", result.stderr_truncated, result.stderr_bytes),
    ] {
        let limit = exec::DEFAULT_OUTPUT_LIMIT;
        if truncated && bytes > limit {
            eprintln!("enclo: {name} was cut at {limit} bytes, the command wrote {bytes}");
        } else if truncated {
            // Under the limit and still cut: the shim could not write it,
            // and its log says why. A full volume is the usual reason.
            eprintln!(
                "enclo: part of {name} is missing. The command wrote {bytes} bytes of it and \
                 they could not all be stored, see {}",
                home.sandbox(id).exec(number).shim_log().display()
            );
        }
    }
    match result.status {
        // The VM is ended with the disk mounted, so the journal keeps the
        // filesystem sound but not the writes that had not reached it yet.
        Status::TimedOut => eprintln!(
            "enclo: the command timed out after {timeout_secs}s and the sandbox was \
             stopped. Its files are kept, except what the command wrote in its last seconds"
        ),
        Status::Failed | Status::NotRun | Status::SandboxStopped => eprintln!(
            "enclo: {}",
            result.error.as_deref().unwrap_or("the command did not run")
        ),
        Status::Exited | Status::Signaled => {}
    }
    Ok(exit_status(&result))
}

/// Waits for an exec without printing, then prints one JSON object.
fn collect(home: &Home, id: &SandboxId, number: u64) -> Result<u8> {
    let result = loop {
        let soon = Instant::now() + Duration::from_millis(100);
        if let Some(result) = exec::wait(home, id, number, Some(soon))? {
            break result;
        }
        if INTERRUPTED.load(Ordering::Relaxed) {
            exec::stop(home, id)?;
            return Ok(interrupted_status(id));
        }
    };
    // Both files are bounded by the output limit, so they fit in memory.
    let limit = exec::DEFAULT_OUTPUT_LIMIT as usize;
    let far = Instant::now();
    let output = exec::wait_with_output(home, id, number, Offsets::default(), far, limit)?;
    print_json(&json!({
        "sandbox": result.sandbox,
        "exec": result.exec,
        "exit_code": result.exit_code,
        "signal": result.signal,
        "timed_out": result.timed_out,
        "stdout": output.stdout.to_text(),
        "stderr": output.stderr.to_text(),
        "duration_ms": result.duration_ms,
        "stdout_truncated": result.stdout_truncated,
        "stderr_truncated": result.stderr_truncated,
        "error": result.error,
    }));
    if let Some(error) = &result.error {
        eprintln!("enclo: {error}");
    }
    Ok(exit_status(&result))
}

fn print_json(value: &serde_json::Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

/// A result's exit code as a process status. A guest's exit code is already
/// in range. The mask is for a result file that was edited by hand.
fn exit_status(result: &ExecResult) -> u8 {
    (result.exit_code & 0xff) as u8
}

fn ls(json: bool) -> Result<u8> {
    let home = Home::from_env()?;
    let all = store::list(&home)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(0);
    }
    if all.is_empty() {
        eprintln!("no sandboxes. Create one with `enclo new`");
        return Ok(0);
    }
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "  {:<12} {:<21} {:<21} {:>8}  STATE",
        "ID", "CREATED", "LAST USED", "DISK"
    )?;
    for info in &all {
        writeln!(
            out,
            "{} {:<12} {:<21} {:<21} {:>8}  {}",
            if info.current { "*" } else { " " },
            info.meta.id,
            info.meta.created,
            info.last_used.as_deref().unwrap_or("never"),
            human_bytes(info.disk_bytes),
            if info.running { "running" } else { "idle" },
        )?;
    }
    Ok(0)
}

/// A size in binary units with one decimal, for a table.
pub(crate) fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["K", "M", "G", "T"];
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1}{}", UNITS[unit])
}

fn rm(targets: &[String], all: bool, force: bool) -> Result<u8> {
    let home = Home::from_env()?;
    let mut failed = false;
    let mut remove = |id: Result<SandboxId>| match id
        .and_then(|id| store::remove(&home, &id, force).map(|()| id))
    {
        Ok(id) => println!("{id}"),
        Err(err) => {
            eprintln!("enclo: {err:#}");
            failed = true;
        }
    };
    if all {
        for info in store::list(&home)? {
            remove(SandboxId::parse(&info.meta.id));
        }
    } else {
        for target in targets {
            remove(store::resolve(&home, target));
        }
    }
    Ok(if failed { EXIT_FAILURE } else { 0 })
}

fn doctor_command() -> Result<u8> {
    let home = Home::from_env()?;
    let passed = doctor::run(&home, &mut |check| {
        println!("{}", check.line());
        if let Some(note) = check.note_line() {
            println!("{note}");
        }
    });
    Ok(if passed { 0 } else { EXIT_FAILURE })
}

fn runner(id: &str, number: u64, lock_fd: i32) -> Result<u8> {
    let home = Home::from_env()?;
    let id = SandboxId::parse(id)?;
    exec::run_detached(&home, &id, number, lock_fd)
        .map_err(|err| anyhow!("exec {number} of {id}: {err:#}"))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| (*s).to_owned()).collect()
    }

    fn parsed(text: &[&str]) -> Invocation {
        parse(&args(text)).unwrap()
    }

    fn refused(text: &[&str]) -> String {
        parse(&args(text)).unwrap_err()
    }

    #[test]
    fn new_takes_its_options_in_any_form() {
        assert_eq!(
            parsed(&["new"]),
            Invocation::New {
                cpus: None,
                memory_mib: None,
                from: None,
                no_network: false,
                json: false
            }
        );
        assert_eq!(
            parsed(&[
                "new",
                "--cpus",
                "4",
                "--memory=512",
                "--from",
                "current",
                "--no-network",
                "--json"
            ]),
            Invocation::New {
                cpus: Some(4),
                memory_mib: Some(512),
                from: Some("current".to_owned()),
                no_network: true,
                json: true
            }
        );
        assert!(refused(&["new", "--cpus", "many"]).contains("--cpus needs a number"));
        assert!(refused(&["new", "--cpus", "300"]).contains("--cpus"));
        assert!(refused(&["new", "--memory"]).contains("--memory needs a value"));
        assert!(refused(&["new", "--json=yes"]).contains("takes no value"));
        assert!(refused(&["new", "extra"]).contains("takes no argument"));
        assert!(refused(&["new", "--bogus"]).contains("no option --bogus"));
    }

    #[test]
    fn one_argument_after_the_id_is_a_shell_line() {
        assert_eq!(
            parsed(&["exec", "current", "echo hello && ls -la"]),
            Invocation::Exec {
                target: "current".to_owned(),
                command: CommandLine::Shell("echo hello && ls -la".to_owned()),
                timeout_secs: None,
                cwd: None,
                env: Vec::new(),
                json: false
            }
        );
    }

    #[test]
    fn arguments_after_two_dashes_are_an_argv_left_alone() {
        assert_eq!(
            parsed(&[
                "exec",
                "sb_k3m9x2pq",
                "--",
                "ls",
                "-la",
                "--json",
                "--",
                "x y"
            ]),
            Invocation::Exec {
                target: "sb_k3m9x2pq".to_owned(),
                command: CommandLine::Argv(args(&["ls", "-la", "--json", "--", "x y"])),
                timeout_secs: None,
                cwd: None,
                env: Vec::new(),
                json: false
            }
        );
        // One argument after the dashes is still an argv, not a shell line.
        match parsed(&["exec", "current", "--", "ls"]) {
            Invocation::Exec { command, .. } => {
                assert_eq!(command, CommandLine::Argv(args(&["ls"])))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn exec_options_may_sit_before_between_or_after() {
        let expected = Invocation::Exec {
            target: "current".to_owned(),
            command: CommandLine::Shell("make".to_owned()),
            timeout_secs: Some(30),
            cwd: Some("/src".to_owned()),
            env: args(&["A=1", "B=two words", "C=x=y"]),
            json: true,
        };
        assert_eq!(
            parsed(&[
                "exec",
                "--timeout",
                "30",
                "current",
                "--env",
                "A=1",
                "--cwd=/src",
                "make",
                "--env=B=two words",
                "--json",
                "--env",
                "C=x=y"
            ]),
            expected
        );
    }

    #[test]
    fn exec_refuses_what_it_cannot_read_one_way() {
        assert!(refused(&["exec"]).contains("needs a sandbox id"));
        assert!(refused(&["exec", "current"]).contains("needs a command"));
        assert!(refused(&["exec", "current", "--"]).contains("needs a command"));
        assert!(refused(&["exec", "current", "ls", "/root"]).contains("takes one command"));
        assert!(refused(&["exec", "current", "ls", "--", "ls"]).contains("not both"));
        assert!(refused(&["exec", "current", "ls", "-la"]).contains("put `--` before"));
        assert!(refused(&["exec", "current", "  "]).contains("empty command"));
        assert!(refused(&["exec", "current", "--timeout", "soon", "ls"]).contains("--timeout"));
        assert!(refused(&["exec", "current", "--timeout", "-5", "ls"]).contains("--timeout"));
        assert!(refused(&["exec", "current", "--cwd"]).contains("--cwd needs a value"));
        assert!(refused(&["exec", "current", "--cpus", "2", "ls"]).contains("no option --cpus"));
    }

    #[test]
    fn run_takes_a_command_and_no_sandbox() {
        assert_eq!(
            parsed(&[
                "run",
                "--cpus",
                "1",
                "--memory",
                "256",
                "--no-network",
                "--timeout",
                "9",
                "uname -a"
            ]),
            Invocation::Run {
                cpus: Some(1),
                memory_mib: Some(256),
                no_network: true,
                timeout_secs: Some(9),
                command: CommandLine::Shell("uname -a".to_owned()),
            }
        );
        match parsed(&["run", "--", "uname", "-a"]) {
            Invocation::Run { command, .. } => {
                assert_eq!(command, CommandLine::Argv(args(&["uname", "-a"])));
            }
            other => panic!("{other:?}"),
        }
        assert!(refused(&["run"]).contains("needs a command"));
        assert!(refused(&["run", "uname", "extra"]).contains("takes one command"));
        assert!(refused(&["run", "--json", "uname"]).contains("no option --json"));
    }

    #[test]
    fn ls_rm_and_doctor() {
        assert_eq!(parsed(&["ls"]), Invocation::Ls { json: false });
        assert_eq!(parsed(&["ls", "--json"]), Invocation::Ls { json: true });
        assert!(refused(&["ls", "sb_k3m9x2pq"]).contains("takes no argument"));

        assert_eq!(
            parsed(&["rm", "sb_k3m9x2pq", "current", "--force"]),
            Invocation::Rm {
                targets: args(&["sb_k3m9x2pq", "current"]),
                all: false,
                force: true
            }
        );
        assert_eq!(
            parsed(&["rm", "--all"]),
            Invocation::Rm {
                targets: Vec::new(),
                all: true,
                force: false
            }
        );
        assert!(refused(&["rm"]).contains("or --all"));
        assert!(refused(&["rm", "--all", "current"]).contains("not both"));

        assert_eq!(parsed(&["doctor"]), Invocation::Doctor);
        assert!(refused(&["doctor", "now"]).contains("takes no argument"));
    }

    #[test]
    fn the_rest_of_the_subcommands() {
        assert_eq!(parsed(&["version"]), Invocation::Version);
        assert_eq!(parsed(&["--version"]), Invocation::Version);
        assert_eq!(parsed(&["help"]), Invocation::Help);
        assert_eq!(parsed(&["-h"]), Invocation::Help);
        // setup and mcp read their own arguments.
        assert_eq!(
            parsed(&["setup", "codex", "--print"]),
            Invocation::Setup(args(&["codex", "--print"]))
        );
        assert_eq!(parsed(&["mcp"]), Invocation::Mcp(Vec::new()));
        assert!(refused(&[]).contains("no command"));
        assert!(refused(&["frobnicate"]).contains("no `enclo frobnicate`"));
    }

    #[test]
    fn the_runner_subcommand_checks_its_three_arguments() {
        assert_eq!(
            parsed(&["_exec", "sb_k3m9x2pq", "12", "5"]),
            Invocation::Runner {
                id: "sb_k3m9x2pq".to_owned(),
                number: 12,
                lock_fd: 5
            }
        );
        assert!(refused(&["_exec", "sb_k3m9x2pq", "../1", "5"]).contains("exec number"));
        assert!(refused(&["_exec", "sb_k3m9x2pq", "0", "5"]).contains("exec number"));
        assert!(refused(&["_exec", "sb_k3m9x2pq", "1", "x"]).contains("descriptor"));
        assert!(refused(&["_exec", "sb_k3m9x2pq"]).contains("started by enclo itself"));
    }

    #[test]
    fn a_command_line_becomes_a_command_with_the_defaults() {
        let command = command_spec(
            CommandLine::Shell("echo hi".to_owned()),
            None,
            None,
            Vec::new(),
        );
        assert_eq!(command.argv, ["sh", "-c", "echo hi"]);
        assert_eq!(command.cwd, "/root");
        assert_eq!(command.env, ["HOME=/root"]);
        assert_eq!(command.timeout_secs, 600);

        let command = command_spec(
            CommandLine::Argv(args(&["ls", "-la"])),
            Some(5),
            Some("/tmp".to_owned()),
            args(&["HOME=/tmp", "A=b"]),
        );
        assert_eq!(command.argv, ["ls", "-la"]);
        assert_eq!((command.cwd.as_str(), command.timeout_secs), ("/tmp", 5));
        // The caller's HOME comes after the default one, and the later entry
        // is the one the agent keeps.
        assert_eq!(command.env, ["HOME=/root", "HOME=/tmp", "A=b"]);
    }

    #[test]
    fn the_usage_fits_on_one_screen() {
        assert!(
            USAGE.lines().count() <= 24,
            "{} lines",
            USAGE.lines().count()
        );
        for line in USAGE.lines() {
            assert!(line.chars().count() <= 80, "too wide: {line}");
        }
        for word in [
            "new", "exec", "run", "ls", "rm", "doctor", "setup", "mcp", "version",
        ] {
            assert!(
                USAGE.contains(&format!("enclo {word}")),
                "{word} is not in the usage"
            );
        }
        assert!(USAGE.contains("| help"));
        // The variables that change the default size, and the size they
        // change, which the usage states as numbers of its own.
        assert!(USAGE.contains(store::CPUS_VAR) && USAGE.contains(store::MEMORY_VAR));
        let size = format!(
            "{} vCPUs and {} MiB",
            store::DEFAULT_CPUS,
            store::DEFAULT_MEMORY_MIB
        );
        assert!(USAGE.contains(&size), "the usage does not say {size}");
    }

    #[test]
    fn sizes_read_like_a_table_column() {
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(1023), "1023B");
        assert_eq!(human_bytes(1024), "1.0K");
        assert_eq!(human_bytes(4_718_592), "4.5M");
        assert_eq!(human_bytes(8 * 1024 * 1024 * 1024), "8.0G");
    }
}
