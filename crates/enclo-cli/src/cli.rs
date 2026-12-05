//! The command line: argument parsing and the subcommands.
//!
//! Arguments are parsed by hand, as `enclo-shim` does, into an
//! [`Invocation`] that holds exactly what was asked. Parsing touches nothing
//! on disk, so it is tested without a home directory. Each subcommand is then
//! a short function over the library: `store` for `new`, `ls` and `rm`,
//! `exec` for `exec`, `kill` and `run`, `vm` for `stop`, `doctor` for
//! `doctor`.
//!
//! Exit statuses. `exec` and `run` exit with the command's own status, 124
//! when it timed out, and 125 whenever enclo itself failed, a bad argument
//! included, so a caller can always tell the command's failure from enclo's.
//! The other subcommands exit with 1 on failure and 2 on a usage error.
//!
//! An interrupted `exec` ends its own command and nothing else: the sandbox
//! stays up with whatever else runs in it. An interrupted `run` does the
//! same, and then removes its sandbox as it would have anyway.
//!
//! What this file leaves out: `mcp` and `setup` hand their arguments to
//! their own files untouched.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use enclo_api::client::Client;
use enclo_api::query::OutputQuery;
use enclo_api::types::{PruneRequest, SandboxState, StartExec, StopSandbox};
use enclo_daemon::policy::Policy;
use enclo_daemon::views;
use serde_json::{Value, json};

use crate::doctor;
use crate::error::{Code, code_of, coded};
use crate::exec::{self, CommandSpec, EndedBy, ExecResult, Followed, Offsets, Request, Status};
use crate::home::Home;
use crate::id::SandboxId;
use crate::mcp;
use crate::setup;
use crate::store::{self, CreateOptions, state_word};
use crate::units::{self, human_bytes};
use crate::vm::{self, INTERRUPTED};

const USAGE: &str = "\
enclo: sandboxes for agent harnesses. A sandbox is a microVM on its own disk.
It boots on the first command and stays up, so files, packages and background
processes persist until it is stopped or has had no command for 15 minutes.

usage:
  enclo new [--cpus N] [--memory MIB] [--from ID] [--idle-timeout DUR]
            [--name NAME] [--network POLICY] [--ttl DUR] [--image REF]
  enclo exec ID [--timeout SECS] [--cwd DIR] [--env K=V]... COMMAND
  enclo run [--cpus N] [--memory MIB] [--network POLICY] [--timeout SECS]
            [--image REF] [--push DIR] COMMAND
  enclo push ID DIR [DEST] [--exclude PATTERN]... [--no-ignore]
  enclo pull ID PATH [DEST]
  enclo kill ID [EXEC | --all]
  enclo prune [--older-than DAYS] [--dry-run]
  enclo config [get KEY | set KEY VALUE | unset KEY]
  enclo stop ID... | --all [--grace SECS]
  enclo ls | use CONTEXT | context [ls | add NAME USER@HOST | rm NAME]
  enclo rm ID... | --all [--force]
  enclo doctor | status | node | deploy USER@HOST [--grant USER] [--remove]
  enclo setup [claude-code|codex] [--print] [--remove] | uninstall [--yes]
  enclo mcp | image [ls | pull REF | rm REF...]
  enclo version | help

Every command but mcp and help takes --json: one JSON document on stdout, and
on failure a last line {\"error\": MESSAGE, \"error_code\": CODE}; exec --json
--stream prints JSON lines. ID is a sandbox id, a name, or `current`.
COMMAND is one argument, run as `sh -c COMMAND`, or an argv after `--`:
  enclo exec current \"sudo apk add htop && htop --version\"
  enclo exec current -- ls -la /home/user
exec and run exit with the command's status, 124 if it timed out, and 125 if
enclo failed or the sandbox went down. kill ends a command; stop shuts the
sandbox down and keeps its disk. run makes a sandbox, runs COMMAND and removes
it; --push copies DIR in first. push copies DIR's contents, less what
.gitignore leaves out, to DEST, ~/<name of DIR> by default; pull copies PATH
to DEST, `.` by default. DUR is seconds or a number with s, m, h or d; 0 means
never. POLICY is public, none (or --no-network), or open where network.open
allows it. REF is an OCI image, enclo's own by default. A sandbox gets
2 vCPUs and 2048 MiB unless `enclo config` or ENCLO_CPUS, ENCLO_MEMORY_MIB,
ENCLO_IDLE_TIMEOUT_SECS say otherwise. Sandboxes live in $ENCLO_HOME, ~/.enclo.
--context NAME or ENCLO_CONTEXT targets a deployed host.
";

/// The longest grace `stop` takes: what its processes get before SIGKILL.
const MAX_GRACE_SECS: u32 = 600;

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

/// What `enclo config` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigAction {
    List,
    Get(String),
    Set(String, String),
    Unset(String),
}

/// What one run of `enclo` was asked to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invocation {
    New {
        cpus: Option<u8>,
        memory_mib: Option<u32>,
        from: Option<String>,
        /// In seconds. Zero means the VM stays up until it is stopped.
        idle_timeout_secs: Option<u64>,
        /// `--network`, or `none` for `--no-network`. `None` keeps what a
        /// copy's source has, or `public`.
        network: Option<Policy>,
        /// `--image`: an OCI reference, or `wolfi`.
        image: Option<String>,
        json: bool,
        /// A name for it, checked against the grammar.
        name: Option<String>,
        /// Its time to live, in seconds. Zero means none.
        ttl_secs: Option<u64>,
    },
    Exec {
        /// An id or `current`, not yet checked.
        target: String,
        command: CommandLine,
        timeout_secs: Option<u64>,
        cwd: Option<String>,
        env: Vec<String>,
        json: bool,
        /// With `json`: JSON lines as the output comes.
        stream: bool,
    },
    Run {
        cpus: Option<u8>,
        memory_mib: Option<u32>,
        /// `--network`, or `none` for `--no-network`. `None` keeps what a
        /// copy's source has, or `public`.
        network: Option<Policy>,
        /// `--image`: an OCI reference, or `wolfi`.
        image: Option<String>,
        timeout_secs: Option<u64>,
        command: CommandLine,
        /// A host directory to copy in first, and run the command in.
        push: Option<String>,
    },
    /// Copies a host directory into a sandbox.
    Push {
        target: String,
        dir: String,
        dest: Option<String>,
        excludes: Vec<String>,
        no_ignore: bool,
    },
    /// Copies a path in a sandbox onto the host.
    Pull {
        target: String,
        path: String,
        dest: Option<String>,
    },
    Ls {
        json: bool,
    },
    Rm {
        targets: Vec<String>,
        all: bool,
        force: bool,
    },
    /// Ends a running command: the one named, every one with `all`, and
    /// with neither the only one there is.
    Kill {
        target: String,
        exec: Option<u64>,
        all: bool,
    },
    /// Shuts sandboxes down. `grace_secs` is what their processes get
    /// between SIGTERM and SIGKILL.
    Stop {
        targets: Vec<String>,
        all: bool,
        grace_secs: u32,
    },
    /// Removes old sandboxes that tools made for one use.
    Prune {
        older_than_days: Option<u64>,
        dry_run: bool,
    },
    /// Shows or changes `config.json`.
    Config {
        action: ConfigAction,
    },
    Image {
        action: ImageAction,
    },
    /// `enclo context` and `enclo use`.
    Context {
        action: ContextAction,
    },
    /// Copies standard input and output to this machine's daemon, for a
    /// client on another machine that ran it over SSH. Not in the usage.
    /// `--user` names the only account it may run as, for a key that sshd
    /// accepts for more than one.
    DialStdio {
        user: Option<String>,
    },
    Deploy(crate::deploy::Options),
    Doctor,
    /// The daemon role. Clients start it; people do not.
    Daemon {
        check_config: bool,
        /// The home to serve, which clients put on the command line so a
        /// process listing says whose daemon it is.
        home: Option<String>,
        /// `--system`: the system daemon of a deployed host, on this
        /// socket, `--socket` or `/run/enclo/enclod.sock`.
        system: Option<PathBuf>,
    },
    Status,
    Node,
    Uninstall {
        yes: bool,
    },
    Setup(Vec<String>),
    Mcp(Vec<String>),
    Version,
    Help,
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
/// The network policy `--network` names, or `none` for `--no-network`,
/// which says the same in fewer words.
fn network_of(scan: &Scan) -> Result<Option<Policy>, String> {
    match (scan.value("network"), scan.switch("no-network")) {
        (Some(_), true) => {
            Err("--network and --no-network say the same thing: give one".to_owned())
        }
        (Some(name), false) => name
            .parse::<Policy>()
            .map(Some)
            .map_err(|e| format!("--network: {e}")),
        (None, true) => Ok(Some(Policy::None)),
        (None, false) => Ok(None),
    }
}

pub fn parse(args: &[String]) -> Result<Invocation, String> {
    let Some((command, rest)) = args.split_first() else {
        return Err("no command given".to_owned());
    };
    match command.as_str() {
        "new" => {
            let scan = scan(
                "new",
                rest,
                &[
                    "cpus",
                    "memory",
                    "from",
                    "idle-timeout",
                    "name",
                    "ttl",
                    "network",
                    "image",
                ],
                &["no-network", "json"],
            )?;
            no_arguments("new", &scan)?;
            if let Some(name) = scan.value("name") {
                crate::id::Name::parse(name).map_err(|e| format!("--name: {e:#}"))?;
            }
            Ok(Invocation::New {
                name: scan.value("name").map(str::to_owned),
                cpus: scan.number("cpus", "a number of vCPUs")?,
                memory_mib: scan.number("memory", "a size in MiB")?,
                from: scan.value("from").map(str::to_owned),
                idle_timeout_secs: scan
                    .value("idle-timeout")
                    .map(|text| {
                        units::parse_duration_secs(text)
                            .map_err(|why| format!("--idle-timeout: {why}"))
                    })
                    .transpose()?,
                network: network_of(&scan)?,
                image: scan.value("image").map(str::to_owned),
                json: scan.switch("json"),
                ttl_secs: scan
                    .value("ttl")
                    .map(|text| {
                        units::parse_duration_secs(text).map_err(|why| format!("--ttl: {why}"))
                    })
                    .transpose()?,
            })
        }
        "exec" => {
            let scan = scan(
                "exec",
                rest,
                &["timeout", "cwd", "env"],
                &["json", "stream"],
            )?;
            if scan.switch("stream") && !scan.switch("json") {
                return Err("--stream goes with --json: it prints JSON lines".to_owned());
            }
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
                stream: scan.switch("stream"),
            })
        }
        "run" => {
            let scan = scan(
                "run",
                rest,
                &["cpus", "memory", "timeout", "push", "network", "image"],
                &["no-network"],
            )?;
            Ok(Invocation::Run {
                cpus: scan.number("cpus", "a number of vCPUs")?,
                memory_mib: scan.number("memory", "a size in MiB")?,
                network: network_of(&scan)?,
                image: scan.value("image").map(str::to_owned),
                timeout_secs: scan.number("timeout", "a number of seconds")?,
                command: command_line("run", &scan, 0)?,
                push: scan.value("push").map(str::to_owned),
            })
        }
        "push" => {
            let scan = scan("push", rest, &["exclude"], &["no-ignore"])?;
            let mut words = scan.positional.clone();
            words.extend(scan.rest.iter().flatten().cloned());
            let (target, dir, dest) = match words.as_slice() {
                [target, dir] => (target.clone(), dir.clone(), None),
                [target, dir, dest] => (target.clone(), dir.clone(), Some(dest.clone())),
                _ => {
                    return Err(
                        "`enclo push` takes a sandbox id, a host directory and at most one \
                         destination in the sandbox"
                            .to_owned(),
                    );
                }
            };
            Ok(Invocation::Push {
                target,
                dir,
                dest,
                excludes: scan.all("exclude"),
                no_ignore: scan.switch("no-ignore"),
            })
        }
        "pull" => {
            let scan = scan("pull", rest, &[], &[])?;
            let mut words = scan.positional.clone();
            words.extend(scan.rest.iter().flatten().cloned());
            let (target, path, dest) = match words.as_slice() {
                [target, path] => (target.clone(), path.clone(), None),
                [target, path, dest] => (target.clone(), path.clone(), Some(dest.clone())),
                _ => {
                    return Err(
                        "`enclo pull` takes a sandbox id, a path in the sandbox and at most \
                         one destination on this machine"
                            .to_owned(),
                    );
                }
            };
            Ok(Invocation::Pull { target, path, dest })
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
        "kill" => {
            let scan = scan("kill", rest, &[], &["all"])?;
            let mut words = scan.positional.clone();
            words.extend(scan.rest.iter().flatten().cloned());
            let all = scan.switch("all");
            let (target, exec) = match words.as_slice() {
                [target] => (target.clone(), None),
                [target, number] => (
                    target.clone(),
                    Some(
                        exec::parse_number(number)
                            .ok_or_else(|| format!("{number:?} is not an exec number"))?,
                    ),
                ),
                [] => return Err("`enclo kill` needs a sandbox id".to_owned()),
                _ => {
                    return Err(
                        "`enclo kill` takes a sandbox id and at most one exec number".to_owned(),
                    );
                }
            };
            if all && exec.is_some() {
                return Err("`enclo kill` takes an exec number or --all, not both".to_owned());
            }
            Ok(Invocation::Kill { target, exec, all })
        }
        "stop" => {
            let scan = scan("stop", rest, &["grace"], &["all"])?;
            let all = scan.switch("all");
            let mut targets = scan.positional.clone();
            targets.extend(scan.rest.iter().flatten().cloned());
            match (all, targets.is_empty()) {
                (true, false) => {
                    return Err("`enclo stop` takes sandbox ids or --all, not both".to_owned());
                }
                (false, true) => {
                    return Err(
                        "`enclo stop` needs the ids of the sandboxes to stop, or --all".to_owned(),
                    );
                }
                _ => {}
            }
            let grace_secs: u32 = scan.number("grace", "a number of seconds")?.unwrap_or(5);
            if grace_secs > MAX_GRACE_SECS {
                return Err(format!(
                    "--grace is at most {MAX_GRACE_SECS} seconds, got {grace_secs}"
                ));
            }
            Ok(Invocation::Stop {
                targets,
                all,
                grace_secs,
            })
        }
        "prune" => {
            let scan = scan("prune", rest, &["older-than"], &["dry-run"])?;
            no_arguments("prune", &scan)?;
            Ok(Invocation::Prune {
                older_than_days: scan
                    .value("older-than")
                    .map(|text| {
                        units::parse_days(text).map_err(|why| format!("--older-than: {why}"))
                    })
                    .transpose()?,
                dry_run: scan.switch("dry-run"),
            })
        }
        "config" => {
            let scan = scan("config", rest, &[], &[])?;
            let mut words = scan.positional.clone();
            words.extend(scan.rest.iter().flatten().cloned());
            let action = match words.as_slice() {
                [] => ConfigAction::List,
                [get, key] if get == "get" => ConfigAction::Get(key.clone()),
                [set, key, value] if set == "set" => ConfigAction::Set(key.clone(), value.clone()),
                [unset, key] if unset == "unset" => ConfigAction::Unset(key.clone()),
                _ => {
                    return Err(
                        "`enclo config` takes nothing, `get KEY`, `set KEY VALUE` or `unset KEY`"
                            .to_owned(),
                    );
                }
            };
            Ok(Invocation::Config { action })
        }
        "image" => {
            let scan = scan("image", rest, &[], &["json"])?;
            let mut words = scan.positional.clone();
            words.extend(scan.rest.iter().flatten().cloned());
            let action = match words.as_slice() {
                [] => ImageAction::List,
                [ls] if ls == "ls" => ImageAction::List,
                [pull, reference] if pull == "pull" => ImageAction::Pull(reference.clone()),
                [rm, references @ ..] if rm == "rm" && !references.is_empty() => {
                    ImageAction::Remove(references.to_vec())
                }
                _ => {
                    return Err("`enclo image` takes `ls`, `pull REF` or `rm REF...`".to_owned());
                }
            };
            Ok(Invocation::Image { action })
        }
        "deploy" => {
            let scan = scan(
                "deploy",
                rest,
                &["name", "artifact", "grant", "port"],
                &["no-use", "dry-run", "no-key", "remove", "purge", "fence"],
            )?;
            let destination = match scan.positional.as_slice() {
                [destination] => destination.clone(),
                _ => {
                    return Err(
                        "`enclo deploy` takes one SSH destination, such as root@203.0.113.7"
                            .to_owned(),
                    );
                }
            };
            Ok(Invocation::Deploy(crate::deploy::Options {
                destination,
                port: scan.number("port", "a port number")?,
                name: scan.value("name").map(str::to_owned),
                no_use: scan.switch("no-use"),
                dry_run: scan.switch("dry-run"),
                artifact: scan.value("artifact").map(PathBuf::from),
                no_key: scan.switch("no-key"),
                grants: scan.all("grant"),
                remove: scan.switch("remove"),
                purge: scan.switch("purge"),
                fence: scan.switch("fence"),
            }))
        }
        "dial-stdio" => {
            let scan = scan("dial-stdio", rest, &["user"], &[])?;
            no_arguments("dial-stdio", &scan)?;
            Ok(Invocation::DialStdio {
                user: scan.value("user").map(str::to_owned),
            })
        }
        "use" => {
            let scan = scan("use", rest, &[], &[])?;
            match scan.positional.as_slice() {
                [name] => Ok(Invocation::Context {
                    action: ContextAction::Use(name.clone()),
                }),
                _ => Err("`enclo use` takes the name of a context, or `local`".to_owned()),
            }
        }
        "context" => {
            let scan = scan("context", rest, &["port", "key", "remote-command"], &[])?;
            let words = scan.positional.clone();
            let action = match words.as_slice() {
                [] => ContextAction::List,
                [ls] if ls == "ls" => ContextAction::List,
                [add, name, ssh] if add == "add" => ContextAction::Add {
                    name: name.clone(),
                    remote: enclo_api::context::Remote {
                        ssh: ssh.clone(),
                        port: scan.number("port", "a port number")?,
                        key: scan.value("key").map(PathBuf::from),
                        remote_command: scan.value("remote-command").map(str::to_owned),
                        arch: None,
                    },
                },
                [rm, name] if rm == "rm" => ContextAction::Remove(name.clone()),
                _ => {
                    return Err(
                        "`enclo context` takes `ls`, `add NAME USER@HOST [--port N] [--key PATH]` \
                         or `rm NAME`"
                            .to_owned(),
                    );
                }
            };
            Ok(Invocation::Context { action })
        }
        "doctor" => {
            no_arguments("doctor", &scan("doctor", rest, &[], &[])?)?;
            Ok(Invocation::Doctor)
        }
        "status" => {
            no_arguments("status", &scan("status", rest, &[], &[])?)?;
            Ok(Invocation::Status)
        }
        "node" => {
            no_arguments("node", &scan("node", rest, &[], &[])?)?;
            Ok(Invocation::Node)
        }
        "uninstall" => {
            let scan = scan("uninstall", rest, &[], &["yes"])?;
            no_arguments("uninstall", &scan)?;
            Ok(Invocation::Uninstall {
                yes: scan.switch("yes"),
            })
        }
        "daemon" => {
            let scan = scan(
                "daemon",
                rest,
                &["home", "socket"],
                &["check-config", "system"],
            )?;
            no_arguments("daemon", &scan)?;
            Ok(Invocation::Daemon {
                check_config: scan.switch("check-config"),
                home: scan.value("home").map(str::to_owned),
                system: scan.switch("system").then(|| {
                    scan.value("socket")
                        .map_or_else(enclo_api::connect::system_socket, PathBuf::from)
                }),
            })
        }
        "setup" => Ok(Invocation::Setup(rest.to_vec())),
        "mcp" => Ok(Invocation::Mcp(rest.to_vec())),
        "version" | "--version" | "-V" => Ok(Invocation::Version),
        "help" | "--help" | "-h" => Ok(Invocation::Help),
        other => Err(format!("there is no `enclo {other}`")),
    }
}

/// Runs `enclo` with the arguments after the program name.
/// Whether this run was asked for JSON: one document on stdout, and on
/// failure a last line `{"error": .., "error_code": ..}`.
static JSON: AtomicBool = AtomicBool::new(false);

pub(crate) fn json_mode() -> bool {
    JSON.load(Ordering::Relaxed)
}

/// Prints one JSON document on stdout, on one line.
fn print_doc(value: &Value) {
    println!("{value}");
}

/// The commands that read `--json` themselves. For the rest it is taken
/// out of the arguments here, so every command takes it.
const PARSES_JSON: [&str; 3] = ["new", "exec", "ls"];

/// Finds `--json` among the options, which end at `--`, and takes it out
/// for a command that does not parse it itself. `mcp` and `help` take no
/// `--json`, so theirs is left for their parser to refuse.
fn take_json(args: &[String]) -> (Vec<String>, bool) {
    let command = args.first().map(String::as_str).unwrap_or("");
    let options_end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let json = args[..options_end].iter().any(|a| a == "--json");
    if !json || matches!(command, "mcp" | "help" | "--help" | "-h") {
        return (args.to_vec(), false);
    }
    if PARSES_JSON.contains(&command) {
        return (args.to_vec(), true);
    }
    let kept = args
        .iter()
        .enumerate()
        .filter(|(at, arg)| !(*at < options_end && *arg == "--json"))
        .map(|(_, arg)| arg.clone())
        .collect();
    (kept, true)
}

/// The last line of a command that failed under `--json`.
fn error_doc(message: &str, code: Code) -> Value {
    json!({ "error": message, "error_code": code.as_str() })
}

pub fn main(args: &[String]) -> ExitCode {
    // What a failure of enclo itself exits with, which depends on the
    // subcommand: see the top of the file.
    let promises_125 = matches!(args.first().map(String::as_str), Some("exec" | "run"));
    let failure = if promises_125 {
        EXIT_ENCLO_FAILED
    } else {
        EXIT_FAILURE
    };
    let (args, json) = take_json(args);
    JSON.store(json, Ordering::Relaxed);
    let args = match take_context(&args) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("enclo: {message}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let args = &args[..];

    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(message) => {
            if args.is_empty() {
                eprint!("{USAGE}");
            } else {
                eprintln!("enclo: {message}\nRun `enclo help` for the usage.");
                if json {
                    print_doc(&error_doc(&message, Code::InvalidArgument));
                }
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
            if json {
                print_doc(&json!({ "version": env!("CARGO_PKG_VERSION") }));
            } else {
                println!("enclo {}", env!("CARGO_PKG_VERSION"));
            }
            Ok(0)
        }
        Invocation::Setup(rest) => return setup::run(&rest),
        Invocation::DialStdio { user } => dial_stdio(user.as_deref()),
        Invocation::Deploy(options) => crate::deploy::run(options),
        Invocation::Context { action } => context_command(action),
        Invocation::Mcp(rest) => return mcp::run(&rest),
        Invocation::New {
            cpus,
            memory_mib,
            from,
            idle_timeout_secs,
            network,
            image,
            json,
            name,
            ttl_secs,
        } => new(
            cpus,
            memory_mib,
            from,
            idle_timeout_secs,
            network,
            image,
            json,
            name,
            ttl_secs,
        ),
        Invocation::Exec {
            target,
            command,
            timeout_secs,
            cwd,
            env,
            json,
            stream,
        } => exec_in(&target, command, timeout_secs, cwd, env, json, stream),
        Invocation::Run {
            cpus,
            memory_mib,
            network,
            image,
            timeout_secs,
            command,
            push,
        } => run(
            cpus,
            memory_mib,
            network,
            image,
            timeout_secs,
            command,
            push,
        ),
        Invocation::Push {
            target,
            dir,
            dest,
            excludes,
            no_ignore,
        } => push_dir(&target, &dir, dest.as_deref(), excludes, no_ignore),
        Invocation::Pull { target, path, dest } => pull_path(&target, &path, dest.as_deref()),
        Invocation::Ls { json } => ls(json),
        Invocation::Rm {
            targets,
            all,
            force,
        } => rm(&targets, all, force),
        Invocation::Kill { target, exec, all } => kill(&target, exec, all),
        Invocation::Stop {
            targets,
            all,
            grace_secs,
        } => stop(&targets, all, grace_secs),
        Invocation::Doctor => doctor_command(),
        Invocation::Daemon {
            check_config,
            home,
            system,
        } => daemon_command(check_config, home, system),
        Invocation::Status => status_command(),
        Invocation::Node => node_command(),
        Invocation::Uninstall { yes } => crate::uninstall::run(yes),
        Invocation::Prune {
            older_than_days,
            dry_run,
        } => prune_command(older_than_days, dry_run),
        Invocation::Config { action } => config_command(action),
        Invocation::Image { action } => image_command(action),
    };
    match outcome {
        Ok(status) => ExitCode::from(status),
        Err(err) => {
            eprintln!("enclo: {err:#}");
            if json {
                let message = format!("{err:#}");
                // exec and run answer with their own object, the error in it.
                print_doc(&if promises_125 {
                    failed_exec_doc(&message, code_of(&err))
                } else {
                    error_doc(&message, code_of(&err))
                });
            }
            ExitCode::from(failure)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn new(
    cpus: Option<u8>,
    memory_mib: Option<u32>,
    from: Option<String>,
    idle_timeout_secs: Option<u64>,
    network: Option<Policy>,
    image: Option<String>,
    json: bool,
    name: Option<String>,
    ttl_secs: Option<u64>,
) -> Result<u8> {
    let (home, client) = connect()?;
    let from = from
        .map(|text| resolve(&home, &client, &text))
        .transpose()?;
    let options = CreateOptions {
        cpus,
        memory_mib,
        // Only an explicit flag overrides what a fork inherits.
        policy: network,
        from,
        label: None,
        idle_timeout_secs,
        name: name.map(|text| crate::id::Name::parse(&text)).transpose()?,
        make_current: true,
        image: None,
        image_ref: image,
    };
    let mut request = enclo_mcp::api::create_request(&home, &options)?;
    request.ttl = ttl_secs.map(|secs| secs.to_string());
    let sandbox = client.create(&request, true, false)?;
    let id = SandboxId::parse(&sandbox.id)?;
    store::set_current(&home, &id)?;
    let mut meta = views::meta_of(&sandbox);
    // As the sandbox's meta.json has it: the timeout it asked for, if any.
    meta.idle_timeout_secs = request
        .idle_timeout
        .as_ref()
        .map(|_| sandbox.idle_timeout_secs);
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
    // The agent puts the image's environment first and fills in HOME and
    // the like after, so `--env HOME=/tmp` wins over both.
    command.env.extend(env);
    command
}

/// Calls `call` again for as long as the daemon is downloading enclo's
/// sandbox image, which it does once, and says how far it is on stderr.
/// Every other outcome is returned as it is.
fn through_download<T>(mut call: impl FnMut() -> Result<T>) -> Result<T> {
    loop {
        match call() {
            Err(err)
                if crate::error::is_retry(&err)
                    && format!("{err}").starts_with(crate::rootfs::DOWNLOADING) =>
            {
                if !json_mode() {
                    // The first sentence: what is happening, and how far.
                    let text = format!("{err}");
                    let first = text.split(". ").next().unwrap_or(&text);
                    eprintln!("{first}");
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            other => return other,
        }
    }
}

fn exec_in(
    target: &str,
    line: CommandLine,
    timeout_secs: Option<u64>,
    cwd: Option<String>,
    env: Vec<String>,
    json: bool,
    json_stream: bool,
) -> Result<u8> {
    let command = command_spec(line, timeout_secs, cwd, env);
    Request::one(command.clone()).check()?;
    let (home, client) = connect()?;
    let id = resolve(&home, &client, target)?;
    catch_signals();
    let number = through_download(|| client.start_exec(id.as_str(), &start_of(&command)))?.id;
    // Ctrl-C while the sandbox was booting: the command started all the
    // same, so it is ended at once.
    if INTERRUPTED.load(Ordering::Relaxed) {
        let _ = client.signal(id.as_str(), number);
        return Ok(interrupted_status(&id, None));
    }
    match (json, json_stream) {
        (true, true) => stream_json(&home, &client, &id, number),
        (true, false) => {
            let (doc, status) = collect(&client, &id, number)?;
            print_json(&doc);
            Ok(status)
        }
        _ => stream(&home, &client, &id, number, command.timeout_secs),
    }
}

/// The exec object of a command that enclo could not run or follow, with
/// the error in it and nothing else, so a caller that asked for JSON gets
/// the shape it expects whatever happened.
fn failed_exec_doc(message: &str, code: Code) -> Value {
    json!({
        "sandbox": null, "exec": null, "exit_code": exec::EXIT_FAILED,
        "signal": null, "timed_out": false, "stdout": "", "stderr": "",
        "duration_ms": 0, "stdout_truncated": false, "stderr_truncated": false,
        "error": message, "error_code": code.as_str(), "ended_by": null,
    })
}

/// `exec --json --stream`: JSON Lines as the output comes. A started line,
/// then stdout and stderr lines, then the result with its output left out,
/// since it was all sent already.
fn stream_json(_home: &Home, client: &Client, id: &SandboxId, number: u64) -> Result<u8> {
    print_json(&json!({ "type": "started", "sandbox": id.as_str(), "exec": number }));
    let followed = {
        let mut out = JsonLines::new("stdout");
        let mut err = JsonLines::new("stderr");
        let followed = follow(client, id, number, &mut out, &mut err)?;
        out.finish();
        err.finish();
        followed
    };
    let result = match followed {
        Followed::Finished(result) => result,
        Followed::Interrupted(_) => return Ok(interrupted_status(id, Some(number))),
    };
    print_json(&json!({
        "type": "result",
        "sandbox": result.sandbox,
        "exec": result.exec,
        "exit_code": result.exit_code,
        "signal": result.signal,
        "timed_out": result.timed_out,
        "stdout": "",
        "stderr": "",
        "duration_ms": result.duration_ms,
        "stdout_truncated": result.stdout_truncated,
        "stderr_truncated": result.stderr_truncated,
        "error": result.error,
        "error_code": result.error_code,
        "ended_by": result.ended_by,
    }));
    if let Some(error) = &result.error {
        eprintln!("enclo: {error}");
    }
    Ok(exit_status(&result))
}

/// A sink that turns what a command writes into JSON lines of one stream:
/// `{"type": "stdout", "data": ..}` for text, cut only between characters,
/// and `"data_base64"` for bytes that are not text.
struct JsonLines {
    kind: &'static str,
    /// The start of a character whose end has not come yet.
    pending: Vec<u8>,
}

impl JsonLines {
    fn new(kind: &'static str) -> JsonLines {
        JsonLines {
            kind,
            pending: Vec::new(),
        }
    }

    /// The lines for `bytes`, with what may be the start of a character
    /// kept for the next call, unless `last`.
    fn encode(&mut self, bytes: &[u8], last: bool) -> Vec<Value> {
        self.pending.extend_from_slice(bytes);
        let keep = if last {
            0
        } else {
            crate::output::incomplete_suffix(&self.pending)
        };
        let ready: Vec<u8> = self.pending.drain(..self.pending.len() - keep).collect();
        if ready.is_empty() {
            return Vec::new();
        }
        vec![match String::from_utf8(ready) {
            Ok(text) => json!({ "type": self.kind, "data": text }),
            Err(e) => json!({
                "type": self.kind,
                "data_base64": crate::base64::encode(e.as_bytes()),
            }),
        }]
    }

    fn finish(&mut self) {
        for line in self.encode(&[], true) {
            print_json(&line);
        }
    }
}

impl Write for JsonLines {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for line in self.encode(bytes, false) {
            print_json(&line);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// How many times one command's reading starts a new daemon.
const MAX_RECONNECTS: u32 = 3;

/// Whether an error is the daemon's going away, and not an answer of it.
fn lost_daemon(err: &anyhow::Error) -> bool {
    (code_of(err) == Code::Unavailable && crate::error::is_retry(err))
        || err
            .chain()
            .any(|cause| cause.downcast_ref::<io::Error>().is_some())
}

#[allow(clippy::too_many_arguments)]
fn run(
    cpus: Option<u8>,
    memory_mib: Option<u32>,
    network: Option<Policy>,
    image: Option<String>,
    timeout_secs: Option<u64>,
    line: CommandLine,
    push: Option<String>,
) -> Result<u8> {
    // Where the pushed directory lands, which is where the command runs.
    let pushed = match &push {
        Some(dir) => {
            let dir = std::fs::canonicalize(dir)
                .map_err(|e| coded(Code::NotFound, format!("{dir}: {e}")))?;
            if !dir.is_dir() {
                return Err(coded(
                    Code::InvalidArgument,
                    format!("--push needs a directory, and {} is not one", dir.display()),
                ));
            }
            let dest = crate::push::default_dest(&dir);
            Some((dir, dest))
        }
        None => None,
    };
    // The pushed directory's full path is known once the push is done.
    let mut command = command_spec(line, timeout_secs, None, Vec::new());
    // Checked before the sandbox is made, so a bad timeout costs nothing.
    Request::one(command.clone()).check()?;
    let (home, client) = connect()?;
    let options = CreateOptions {
        cpus,
        memory_mib,
        policy: network,
        image_ref: image,
        label: Some("run".to_owned()),
        // A sandbox that is about to be removed should not become `current`.
        make_current: false,
        ..CreateOptions::default()
    };
    // Caught before the sandbox exists, so a signal at any moment from here
    // on still leads to the removal below.
    catch_signals();
    let request = enclo_mcp::api::create_request(&home, &options)?;
    let id = SandboxId::parse(&client.create(&request, true, false)?.id)?;

    let copied = match &pushed {
        Some((dir, dest)) if !INTERRUPTED.load(Ordering::Relaxed) => through_download(|| {
            enclo_mcp::api::push(
                &client,
                &id,
                dir,
                dest,
                &crate::push::PushOptions::default(),
            )
        })
        .map(|done| command.cwd = done.dest),
        _ => Ok(()),
    };
    let mut document = None;
    let outcome = if INTERRUPTED.load(Ordering::Relaxed) {
        Ok(interrupted_status(&id, None))
    } else if let Err(err) = copied {
        Err(err)
    } else {
        match through_download(|| client.start_exec(id.as_str(), &start_of(&command))) {
            Ok(_) if INTERRUPTED.load(Ordering::Relaxed) => Ok(interrupted_status(&id, None)),
            started if json_mode() => started.and_then(|exec| {
                let (doc, status) = collect(&client, &id, exec.id)?;
                document = Some(doc);
                Ok(status)
            }),
            started => {
                started.and_then(|exec| stream(&home, &client, &id, exec.id, command.timeout_secs))
            }
        }
    };
    // The VM goes at once, with its disk unmounted, and then the sandbox.
    let removed = client.delete(id.as_str(), true);
    if let Err(err) = &removed {
        eprintln!("enclo: the sandbox {id} was left behind: {err:#}");
    }
    if let Some(mut doc) = document {
        doc["removed"] = json!(removed.is_ok());
        print_json(&doc);
    }
    outcome
}

fn push_dir(
    target: &str,
    dir: &str,
    dest: Option<&str>,
    excludes: Vec<String>,
    no_ignore: bool,
) -> Result<u8> {
    let (home, client) = connect()?;
    let id = resolve(&home, &client, target)?;
    let options = crate::push::PushOptions {
        excludes,
        no_ignore,
    };
    let dir =
        std::fs::canonicalize(dir).map_err(|e| coded(Code::NotFound, format!("{dir}: {e}")))?;
    if !dir.is_dir() {
        return Err(coded(
            Code::InvalidArgument,
            format!("{} is not a directory", dir.display()),
        ));
    }
    let dest = dest.map_or_else(|| crate::push::default_dest(&dir), str::to_owned);
    crate::push::check_transfer_path(&dest, "the destination")?;
    let done = through_download(|| enclo_mcp::api::push(&client, &id, &dir, &dest, &options))?;
    for (path, why) in done.host_skipped.iter().take(20) {
        eprintln!("enclo: skipped {}: {why}", path.display());
    }
    if json_mode() {
        print_doc(&json!({
            "sandbox": id.as_str(), "dest": done.dest, "files": done.files, "dirs": done.dirs,
            "links": done.links, "bytes": done.bytes, "ignored": done.ignored,
            "skipped": done.skipped, "worktree": done.worktree,
        }));
        return Ok(0);
    }
    if done.worktree {
        eprintln!(
            "enclo: {} is a git worktree: its repository went to .git in its place",
            dir.display()
        );
    }
    println!(
        "pushed {} to {} in {id}{}{}",
        counted(done.files, done.dirs, done.links, done.bytes),
        done.dest,
        match done.ignored {
            0 => String::new(),
            n => format!(", {n} ignored"),
        },
        match done.skipped {
            0 => String::new(),
            n => format!(", {n} skipped"),
        },
    );
    Ok(0)
}

fn pull_path(target: &str, path: &str, dest: Option<&str>) -> Result<u8> {
    let (home, client) = connect()?;
    let id = resolve(&home, &client, target)?;
    catch_signals();
    crate::push::check_transfer_path(path, "the path to pull")?;
    let dest = Path::new(dest.unwrap_or("."));
    // Checked before anything is asked of the sandbox.
    crate::pull::check_landing(path, dest)?;
    let mut stream = client.get_tar(id.as_str(), path)?;
    let done = crate::pull::unpack(stream.body(), path, dest)?;
    for (member, why) in done.skipped.iter().take(20) {
        eprintln!("enclo: skipped {}: {why}", String::from_utf8_lossy(member));
    }
    if json_mode() {
        let skipped: Vec<Value> = done
            .skipped
            .iter()
            .map(|(member, why)| json!({ "path": String::from_utf8_lossy(member), "reason": why }))
            .collect();
        print_doc(&json!({
            "sandbox": id.as_str(), "path": path, "dest": done.target.display().to_string(),
            "files": done.files, "dirs": done.dirs, "links": done.links, "bytes": done.bytes,
            "skipped": skipped,
        }));
        return Ok(0);
    }
    println!(
        "pulled {} from {path} in {id} to {}{}",
        counted(done.files, done.dirs, done.links, done.bytes),
        done.target.display(),
        match done.skipped_count {
            0 => String::new(),
            n => format!(", {n} skipped"),
        },
    );
    Ok(0)
}

fn prune_command(older_than_days: Option<u64>, dry_run: bool) -> Result<u8> {
    let home = Home::from_env()?;
    let older_than_days = match older_than_days {
        Some(days) => days,
        None => match crate::config::load(&home)?.prune_days {
            Some(0) => {
                return Err(coded(
                    Code::InvalidArgument,
                    format!(
                        "pruning is turned off: {} is 0. Pass --older-than to prune anyway",
                        crate::config::PRUNE
                    ),
                ));
            }
            Some(days) => days,
            None => crate::config::DEFAULT_PRUNE_DAYS,
        },
    };
    let (home, client) = connect()?;
    let report = client.prune(&PruneRequest {
        older_than_days,
        made_by: store::PRUNABLE_LABELS.map(str::to_owned).to_vec(),
        dry_run,
        limit: None,
        keep: store::current(&home)
            .ok()
            .flatten()
            .map(|id| id.to_string())
            .into_iter()
            .collect(),
    })?;
    if json_mode() {
        let removed: Vec<Value> = report
            .removed
            .iter()
            .map(|r| json!({ "id": r.id, "label": r.made_by, "last_used": r.last_used_at }))
            .collect();
        let kept: Vec<Value> = report
            .kept
            .iter()
            .map(|k| json!({ "id": k.id, "reason": k.reason }))
            .collect();
        print_doc(&json!({ "removed": removed, "kept": kept, "dry_run": dry_run }));
        if let Some(failed) = report.failed.first() {
            print_doc(&error_doc(
                &format!("could not remove {}: {}", failed.id, failed.reason),
                Code::Internal,
            ));
        }
        return Ok(if report.failed.is_empty() {
            0
        } else {
            EXIT_FAILURE
        });
    }
    let verb = if dry_run { "would remove" } else { "removed" };
    for removed in &report.removed {
        println!("{verb} {}", removed.id);
    }
    for failed in &report.failed {
        eprintln!("enclo: could not remove {}: {}", failed.id, failed.reason);
    }
    let age = match older_than_days {
        0 => String::new(),
        days => format!(", unused for more than {days} days"),
    };
    eprintln!(
        "{} {} sandbox{}{age}. Only unnamed ones made by `enclo run`, `enclo doctor` and the MCP \
         server are pruned.",
        if dry_run { "would remove" } else { "removed" },
        report.removed.len(),
        if report.removed.len() == 1 { "" } else { "es" },
    );
    Ok(if report.failed.is_empty() {
        0
    } else {
        EXIT_FAILURE
    })
}

/// What `enclo context` or `enclo use` was asked to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextAction {
    List,
    Add {
        name: String,
        remote: enclo_api::context::Remote,
    },
    Remove(String),
    Use(String),
}

fn context_command(action: ContextAction) -> Result<u8> {
    use enclo_api::context::{Contexts, LOCAL};
    let home = Home::from_env()?;
    let mut contexts = Contexts::load(home.root())?;
    match action {
        ContextAction::List => {
            let current = contexts.resolve(CONTEXT.get().map(String::as_str))?.name;
            if json_mode() {
                print_doc(&json!({
                    "current": current,
                    "contexts": contexts.contexts,
                }));
                return Ok(0);
            }
            let mark = |name: &str| if name == current { "*" } else { " " };
            println!("{} {:<16} this machine", mark(LOCAL), LOCAL);
            for (name, remote) in &contexts.contexts {
                let port = remote
                    .port
                    .map(|p| format!(" port {p}"))
                    .unwrap_or_default();
                let arch = remote
                    .arch
                    .as_deref()
                    .map(|a| format!(", {a}"))
                    .unwrap_or_default();
                println!("{} {:<16} ssh {}{port}{arch}", mark(name), name, remote.ssh);
            }
        }
        ContextAction::Add { name, remote } => {
            contexts.add(&name, remote)?;
            contexts.save(home.root())?;
            if !json_mode() {
                println!("added context {name}. `enclo use {name}` makes it current");
            }
        }
        ContextAction::Remove(name) => {
            contexts.remove(&name)?;
            contexts.save(home.root())?;
            if !json_mode() {
                println!("removed context {name}");
            }
        }
        ContextAction::Use(name) => {
            contexts.use_context(&name)?;
            contexts.save(home.root())?;
            if !json_mode() {
                println!("new commands and new harness sessions use {name}");
            }
        }
    }
    Ok(0)
}

/// `enclo dial-stdio`: this machine's daemon, on standard input and
/// output. A forced command in `authorized_keys` runs it for a client on
/// another machine.
fn dial_stdio(user: Option<&str>) -> Result<u8> {
    if let Some(user) = user {
        let me = login_name();
        if !same_login(user, &me) {
            return Err(crate::error::coded(
                crate::error::Code::PolicyDenied,
                format!("this key reaches the daemon of {user}, and this login is {me}"),
            ));
        }
    }
    let home = Home::from_env()?;
    let program = std::env::current_exe().context("finding this program, to start the daemon")?;
    let client = enclo_api::connect::this_machine(home.root(), &program)?;
    let stream = enclo_sys::UnixStream::connect(client.socket())
        .with_context(|| format!("connecting to {}", client.socket().display()))?;
    enclo_api::transport::pump(stream)?;
    Ok(0)
}

/// Who this process logged in as, the way sshd set it: `DOMAIN\user` on
/// Windows, the user's name elsewhere.
fn login_name() -> String {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    if cfg!(windows) {
        format!("{}\\{}", var("USERDOMAIN"), var("USERNAME"))
    } else if !var("USER").is_empty() {
        var("USER")
    } else {
        var("LOGNAME")
    }
}

/// Whether two login names are one account: on Windows without regard to
/// case, as Windows compares them.
fn same_login(a: &str, b: &str) -> bool {
    !a.is_empty()
        && if cfg!(windows) {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
}

/// What `enclo image` was asked to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageAction {
    List,
    Pull(String),
    Remove(Vec<String>),
}

fn image_command(action: ImageAction) -> Result<u8> {
    let (_home, client) = connect()?;
    let show = |image: &enclo_api::types::ImageInfo| {
        format!(
            "{:<18} {:<36} {:>8}  {}{}",
            image.id,
            image.references.first().map_or("-", String::as_str),
            human_bytes(image.size_bytes),
            match image.sandboxes {
                0 => "no sandboxes".to_owned(),
                1 => "1 sandbox".to_owned(),
                n => format!("{n} sandboxes"),
            },
            if image.bundled {
                ", comes with enclo"
            } else {
                ""
            }
        )
    };
    match action {
        ImageAction::List => {
            let images = client.images()?;
            if json_mode() {
                print_doc(&serde_json::to_value(&images)?);
                return Ok(0);
            }
            for image in &images {
                println!("{}", show(image));
            }
        }
        ImageAction::Pull(reference) => {
            if !json_mode() {
                eprintln!("pulling {reference}, which can take a minute the first time");
            }
            let image = through_download(|| client.pull_image(&reference))?;
            if json_mode() {
                print_doc(&serde_json::to_value(&image)?);
                return Ok(0);
            }
            println!("{}", show(&image));
        }
        ImageAction::Remove(references) => {
            let mut failed = false;
            for reference in references {
                match client.remove_image(&reference) {
                    Ok(image) if !json_mode() => println!("removed {}", show(&image)),
                    Ok(image) => print_doc(&serde_json::to_value(&image)?),
                    Err(err) => {
                        eprintln!("enclo: {err:#}");
                        failed = true;
                    }
                }
            }
            if failed {
                return Ok(EXIT_FAILURE);
            }
        }
    }
    Ok(0)
}

fn config_command(action: ConfigAction) -> Result<u8> {
    use crate::config;
    let home = Home::from_env()?;
    match action {
        ConfigAction::List => {
            let loaded = config::load(&home);
            if let Err(err) = &loaded {
                eprintln!("enclo: {err:#}");
            }
            if json_mode() {
                print_settings(&config::effective(loaded.as_ref().ok()));
                return Ok(0);
            }
            for setting in config::effective(loaded.as_ref().ok()) {
                println!(
                    "{:<30} {:<10} {}",
                    setting.key,
                    setting.value.as_deref().unwrap_or("-"),
                    setting.source
                );
            }
        }
        ConfigAction::Get(key) => {
            let config = config::load(&home)?;
            let value = config::get(&config, &key)?;
            if json_mode() {
                print_doc(&json!({ "key": key, "value": value }));
                return Ok(if value.is_some() { 0 } else { EXIT_FAILURE });
            }
            match value {
                Some(value) => println!("{value}"),
                None => return Ok(EXIT_FAILURE),
            }
        }
        ConfigAction::Set(key, value) => {
            let normalised =
                config::normalise(&key, &value, store::max_cpus(), store::max_memory_mib())?;
            if key == config::BASE {
                store::resolve(&home, &value)
                    .with_context(|| format!("{} must name a sandbox that exists", config::BASE))?;
            }
            config::set(&home, &key, normalised)?;
        }
        ConfigAction::Unset(key) => config::unset(&home, &key)?,
    }
    // After a change, the settings as they now are.
    if json_mode() {
        print_settings(&config::effective(config::load(&home).ok().as_ref()));
    }
    Ok(0)
}

fn print_settings(settings: &[crate::config::Setting]) {
    let settings: Vec<Value> = settings
        .iter()
        .map(|s| json!({ "key": s.key, "value": s.value, "source": s.source }))
        .collect();
    print_doc(&json!({ "settings": settings }));
}

/// "3 files (1.2M), 2 directories, 1 link", leaving out what is zero.
fn counted(files: u64, dirs: u64, links: u64, bytes: u64) -> String {
    let plural = |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut parts = vec![format!(
        "{} ({})",
        plural(files, "file", "files"),
        human_bytes(bytes)
    )];
    if dirs > 0 {
        parts.push(plural(dirs, "directory", "directories"));
    }
    if links > 0 {
        parts.push(plural(links, "link", "links"));
    }
    parts.join(", ")
}

/// Which signal it was, for the exit status.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn on_signal(signal: libc::c_int) {
    // Storing to an atomic is all a signal handler may safely do here.
    SIGNAL.store(signal, Ordering::Relaxed);
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// Ctrl+C, Ctrl+Break and the console closing, on Windows, which count as
/// SIGINT, SIGTERM and SIGHUP do on Unix.
#[cfg(windows)]
unsafe extern "system" fn on_ctrl(event: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT};
    let signal = match event {
        CTRL_C_EVENT => 2,
        CTRL_BREAK_EVENT => 15,
        CTRL_CLOSE_EVENT => 1,
        _ => return 0,
    };
    SIGNAL.store(signal, Ordering::Relaxed);
    INTERRUPTED.store(true, Ordering::Relaxed);
    1
}

/// Makes Ctrl-C, a hangup and a polite kill end the command in the sandbox
/// instead of only ending this process. The command belongs to the
/// sandbox's supervisor, so without this it would go on until its timeout.
///
/// A signal that was already being ignored stays ignored. That is how
/// `nohup` asks a program to survive a hangup, and how a shell script keeps
/// Ctrl-C away from its background jobs.
#[cfg(windows)]
fn catch_signals() {
    // SAFETY: a handler that lives as long as the process and only stores
    // to atomics.
    unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_ctrl), 1) };
}

#[cfg(unix)]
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
fn interrupted_status(id: &SandboxId, number: Option<u64>) -> u8 {
    match number {
        Some(number) => eprintln!(
            "enclo: interrupted, so exec {number} in {id} was stopped. The sandbox is still \
             running"
        ),
        None => eprintln!("enclo: interrupted before the command started in {id}"),
    }
    (128 + SIGNAL.load(Ordering::Relaxed)).clamp(129, 255) as u8
}

/// Follows a running exec on this process's stdout and stderr, then reports
/// what enclo has to add and returns the exit status.
fn stream(
    home: &Home,
    client: &Client,
    id: &SandboxId,
    number: u64,
    timeout_secs: u64,
) -> Result<u8> {
    let followed = {
        let mut out = io::stdout().lock();
        let mut err = io::stderr().lock();
        follow(client, id, number, &mut out, &mut err)?
    };
    let result = match followed {
        Followed::Finished(result) => result,
        Followed::Interrupted(_) => return Ok(interrupted_status(id, Some(number))),
    };
    for (name, truncated, bytes) in [
        ("stdout", result.stdout_truncated, result.stdout_bytes),
        ("stderr", result.stderr_truncated, result.stderr_bytes),
    ] {
        let limit = exec::DEFAULT_OUTPUT_LIMIT;
        if truncated && bytes > limit {
            eprintln!("enclo: {name} was cut at {limit} bytes, the command wrote {bytes}");
        } else if truncated {
            // Under the limit and still cut: the supervisor could not write
            // it, and its log says why. A full volume is the usual reason.
            eprintln!(
                "enclo: part of {name} is missing. The command wrote {bytes} bytes of it and \
                 they could not all be stored, see {}",
                home.sandbox(id).shim_log().display()
            );
        }
    }
    match result.status {
        // Its processes were ended inside the guest, and the sandbox went
        // on with everything else in it.
        Status::TimedOut => eprintln!(
            "enclo: the command timed out after {timeout_secs}s and was stopped. The sandbox is \
             still running, with its files"
        ),
        Status::Signaled if result.ended_by == Some(EndedBy::Kill) => {
            eprintln!("enclo: the command was ended by `enclo kill`. The sandbox is still running")
        }
        Status::Failed | Status::NotRun | Status::SandboxStopped => eprintln!(
            "enclo: {}",
            result.error.as_deref().unwrap_or("the command did not run")
        ),
        Status::Exited | Status::Signaled => {}
    }
    Ok(exit_status(&result))
}

/// Waits for an exec without printing, then prints one JSON object.
fn collect(client: &Client, id: &SandboxId, number: u64) -> Result<(Value, u8)> {
    let result = loop {
        let output = client.output(
            id.as_str(),
            number,
            &OutputQuery {
                wait_ms: Some(100),
                max_bytes: Some(1),
                until_exit: Some(true),
                ..OutputQuery::default()
            },
        )?;
        if let Some(result) = views::result_of(&output.exec) {
            break result;
        }
        if INTERRUPTED.load(Ordering::Relaxed) {
            client.signal(id.as_str(), number)?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let exec = client.exec(id.as_str(), number)?;
                if exec.result.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let status = interrupted_status(id, Some(number));
            return Ok((failed_exec_doc("interrupted", Code::Internal), status));
        }
    };
    // Both streams are bounded by the output limit, so they fit in memory.
    let output = client.output(
        id.as_str(),
        number,
        &OutputQuery {
            max_bytes: Some(exec::DEFAULT_OUTPUT_LIMIT),
            ends: Some(true),
            ..OutputQuery::default()
        },
    )?;
    let progress = views::progress_of(&output)?;
    let doc = json!({
        "sandbox": result.sandbox,
        "exec": result.exec,
        "exit_code": result.exit_code,
        "signal": result.signal,
        "timed_out": result.timed_out,
        "stdout": progress.stdout.to_text(),
        "stderr": progress.stderr.to_text(),
        "duration_ms": result.duration_ms,
        "stdout_truncated": result.stdout_truncated,
        "stderr_truncated": result.stderr_truncated,
        "error": result.error,
        "error_code": result.error_code,
        "ended_by": result.ended_by,
    });
    if let Some(error) = &result.error {
        eprintln!("enclo: {error}");
    }
    Ok((doc, exit_status(&result)))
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
    let (home, client) = connect()?;
    let current = store::current(&home).ok().flatten();
    let all: Vec<store::Info> = client
        .list()?
        .iter()
        .map(|sandbox| views::info_of(sandbox, current.as_ref().map(SandboxId::as_str)))
        .collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(0);
    }
    if all.is_empty() {
        eprintln!("no sandboxes. Create one with `enclo new`");
        return Ok(0);
    }
    let mut out = io::stdout().lock();
    let width = all
        .iter()
        .filter_map(|info| info.meta.name.as_ref().map(String::len))
        .max()
        .unwrap_or(0)
        .max(4);
    writeln!(
        out,
        "  {:<12} {:<width$} {:<12} {:<21} {:<21} {:>8}",
        "ID", "NAME", "STATE", "CREATED", "LAST USED", "DISK"
    )?;
    for info in &all {
        writeln!(
            out,
            "{} {:<12} {:<width$} {:<12} {:<21} {:<21} {:>8}",
            if info.current { "*" } else { " " },
            info.meta.id,
            info.meta.name.as_deref().unwrap_or("-"),
            state_word(info.state, info.commands),
            info.meta.created,
            info.last_used.as_deref().unwrap_or("never"),
            human_bytes(info.disk_bytes),
        )?;
    }
    Ok(0)
}

fn rm(targets: &[String], all: bool, force: bool) -> Result<u8> {
    let (home, client) = connect()?;
    let mut failed: Option<anyhow::Error> = None;
    let mut removed = Vec::new();
    let mut remove = |id: Result<SandboxId>| match id
        .and_then(|id| client.delete(id.as_str(), force).map(|()| id))
    {
        Ok(id) => {
            if !json_mode() {
                println!("{id}");
            }
            removed.push(id.to_string());
        }
        Err(err) => {
            eprintln!("enclo: {err:#}");
            failed = Some(err);
        }
    };
    if all {
        for sandbox in client.list()? {
            remove(SandboxId::parse(&sandbox.id));
        }
    } else {
        for target in targets {
            remove(resolve(&home, &client, target));
        }
    }
    if json_mode() {
        print_doc(&json!({ "removed": removed }));
        if let Some(err) = &failed {
            // The last line says what failed, as for any command.
            print_doc(&error_doc(&format!("{err:#}"), code_of(err)));
        }
    }
    Ok(if failed.is_some() { EXIT_FAILURE } else { 0 })
}

fn doctor_command() -> Result<u8> {
    let home = Home::from_env()?;
    let mut checks = Vec::new();
    let passed = doctor::run(&home, &mut |check| {
        if json_mode() {
            checks.push(json!({
                "name": check.name, "ok": check.ok, "detail": check.detail, "note": check.note,
            }));
        } else {
            println!("{}", check.line());
            if let Some(note) = check.note_line() {
                println!("{note}");
            }
        }
    });
    if json_mode() {
        print_doc(&json!({ "ok": passed, "checks": checks }));
    }
    Ok(if passed { 0 } else { EXIT_FAILURE })
}

/// `enclo daemon`: runs the daemon of this home until it exits, or with
/// `--check-config` reads the config file and says whether it loads.
fn daemon_command(check_config: bool, home: Option<String>, system: Option<PathBuf>) -> Result<u8> {
    let home = match home {
        Some(dir) => {
            let dir = std::path::PathBuf::from(dir);
            if !dir.is_absolute() {
                return Err(coded(
                    Code::InvalidArgument,
                    format!("--home must be an absolute path, got {}", dir.display()),
                ));
            }
            Home::at(dir)
        }
        None => Home::from_env()?,
    };
    if check_config {
        crate::config::load(&home)?;
        if !json_mode() {
            println!("{} loads", home.config_file().display());
        }
        return Ok(0);
    }
    enclo_daemon::daemon::run(home, system)?;
    Ok(0)
}

fn kill(target: &str, number: Option<u64>, all: bool) -> Result<u8> {
    let (home, client) = connect()?;
    let id = resolve(&home, &client, target)?;
    let running: Vec<u64> = client
        .execs(id.as_str(), true)?
        .iter()
        .map(|exec| exec.id)
        .collect();
    let which: Vec<u64> = match (number, all) {
        (Some(number), _) => vec![number],
        (None, true) => running,
        (None, false) => match running.as_slice() {
            [] => {
                if json_mode() {
                    print_doc(&json!({ "sandbox": id.as_str(), "ended": [], "pending": [] }));
                } else {
                    println!("sandbox {id} is not running a command");
                }
                return Ok(0);
            }
            [only] => vec![*only],
            several => {
                let list: Vec<String> = several.iter().map(u64::to_string).collect();
                return Err(coded(
                    Code::Conflict,
                    format!(
                        "sandbox {id} is running {} commands, execs {}. Name the one to end, \
                         or pass --all",
                        several.len(),
                        list.join(", ")
                    ),
                ));
            }
        },
    };
    let (mut ended, mut pending) = (Vec::new(), Vec::new());
    for number in which {
        let signalled = client.signal(id.as_str(), number)?;
        if signalled.ended {
            ended.push(number);
        }
        if signalled.pending {
            pending.push(number);
        }
    }
    if json_mode() {
        print_doc(&json!({
            "sandbox": id.as_str(), "ended": ended, "pending": pending,
        }));
        return Ok(if pending.is_empty() { 0 } else { EXIT_FAILURE });
    }
    if ended.is_empty() && pending.is_empty() {
        println!("sandbox {id} is not running a command");
    }
    for number in &ended {
        println!("ended exec {number} in {id}");
    }
    for number in &pending {
        eprintln!("enclo: exec {number} in {id} was still running when enclo stopped waiting");
    }
    Ok(if pending.is_empty() { 0 } else { EXIT_FAILURE })
}

fn stop(targets: &[String], all: bool, grace_secs: u32) -> Result<u8> {
    let (home, client) = connect()?;
    let request = StopSandbox {
        grace_secs: Some(grace_secs),
        if_idle: false,
    };
    let outcomes: Vec<(String, Result<vm::Stopped>)> = if all {
        // The ones that are up, all at once, as the interim command did.
        let up: Vec<String> = client
            .list()?
            .into_iter()
            .filter(|s| !matches!(s.state, SandboxState::Stopped | SandboxState::Failed))
            .map(|s| s.id)
            .collect();
        let threads: Vec<_> = up
            .into_iter()
            .map(|id| {
                let (client, request) = (client.clone(), request.clone());
                std::thread::spawn(move || {
                    let outcome = client
                        .stop(&id, &request)
                        .map(|stopped| views::stopped_of(&stopped));
                    (id, outcome)
                })
            })
            .collect();
        threads
            .into_iter()
            .filter_map(|thread| thread.join().ok())
            .collect()
    } else {
        targets
            .iter()
            .map(|target| match resolve(&home, &client, target) {
                Ok(id) => (
                    id.to_string(),
                    client
                        .stop(id.as_str(), &request)
                        .map(|stopped| views::stopped_of(&stopped)),
                ),
                Err(err) => (target.clone(), Err(err)),
            })
            .collect()
    };
    if json_mode() {
        let mut stopped_docs = Vec::new();
        let mut failure = None;
        for (id, outcome) in outcomes {
            match outcome {
                Ok(stopped) => stopped_docs.push(json!({
                    "sandbox": id, "was_running": stopped.was_running, "clean": stopped.clean,
                    "forced": stopped.forced, "detail": stopped.detail,
                })),
                Err(err) => {
                    eprintln!("enclo: {err:#}");
                    failure = Some(err);
                }
            }
        }
        print_doc(&json!({ "stopped": stopped_docs }));
        if let Some(err) = &failure {
            print_doc(&error_doc(&format!("{err:#}"), code_of(err)));
        }
        return Ok(if failure.is_some() { EXIT_FAILURE } else { 0 });
    }
    let mut failed = false;
    for (id, outcome) in outcomes {
        match outcome {
            Ok(stopped) if !stopped.was_running => println!("{id} was not running"),
            Ok(stopped) if stopped.clean && !stopped.forced => println!("{id} stopped"),
            Ok(stopped) => println!(
                "{id} stopped{}{}",
                if stopped.forced { " by force" } else { "" },
                if stopped.detail.is_empty() {
                    String::new()
                } else {
                    format!(": {}", stopped.detail)
                }
            ),
            Err(err) => {
                eprintln!("enclo: {err:#}");
                failed = true;
            }
        }
    }
    Ok(if failed { EXIT_FAILURE } else { 0 })
}

/// A client of this home's daemon, which is started when none answers.
/// The `--context` of this command, if it named one.
static CONTEXT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// A client of the daemon of this command's context, started when it is
/// this machine's and not running.
fn connect() -> Result<(Home, Client)> {
    let home = Home::from_env()?;
    let program = std::env::current_exe().context("finding this program, to start the daemon")?;
    let (client, _) =
        enclo_api::connect::resolve(home.root(), &program, CONTEXT.get().map(String::as_str))?;
    Ok((home, client))
}

/// Takes `--context NAME` from anywhere before a `--`.
fn take_context(args: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            out.push(arg.clone());
            out.extend(iter.cloned());
            break;
        }
        let name = if arg == "--context" {
            Some(iter.next().ok_or("--context needs a name")?.clone())
        } else {
            arg.strip_prefix("--context=").map(str::to_owned)
        };
        match name {
            Some(name) => {
                if CONTEXT.set(name).is_err() {
                    return Err("--context is given twice".to_owned());
                }
            }
            None => out.push(arg.clone()),
        }
    }
    Ok(out)
}

/// The id of a sandbox that exists, from what was typed: `current`, which
/// is this client's own, an id, or a name, which the daemon looks up.
fn resolve(home: &Home, client: &Client, text: &str) -> Result<SandboxId> {
    if text == store::CURRENT {
        let id = store::current(home)?.ok_or_else(|| {
            anyhow::anyhow!("there is no current sandbox. Create one with `enclo new`")
        })?;
        return match client.find(id.as_str())? {
            Some(_) => Ok(id),
            None => Err(coded(
                Code::NotFound,
                format!("the current sandbox {id} no longer exists. Create one with `enclo new`"),
            )),
        };
    }
    SandboxId::parse(&client.get(text)?.id)
}

/// What the daemon is asked to start for a command line.
fn start_of(command: &CommandSpec) -> StartExec {
    views::start_of(command)
}

/// Copies an exec's output to `out` and `err` as the daemon has it, until
/// the exec is over. Memory use is one read's worth, however much the
/// command prints. When the caller's flag is raised the exec is ended and
/// the sandbox is left as it is. A sink that stops accepting data is
/// dropped and the command runs on.
fn follow(
    client: &Client,
    id: &SandboxId,
    number: u64,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<Followed> {
    let mut at = Offsets::default();
    let mut reconnects = 0;
    let (mut out_open, mut err_open) = (true, true);
    let mut ended: Option<Instant> = None;
    loop {
        let read = client.output(
            id.as_str(),
            number,
            &OutputQuery {
                stdout: Some(at.stdout),
                stderr: Some(at.stderr),
                wait_ms: Some(250),
                // Small, so this process stays small however much it
                // copies: a read is JSON, and a byte can take six there.
                max_bytes: Some(128 * 1024),
                ..OutputQuery::default()
            },
        );
        let output = match read {
            Ok(output) => output,
            // The daemon went away under the command, which runs on in its
            // sandbox. A new daemon adopts it, and the reading goes on from
            // where it was.
            Err(e) if lost_daemon(&e) && reconnects < MAX_RECONNECTS => {
                reconnects += 1;
                eprintln!("enclo: the daemon went away, so a new one is started: {e:#}");
                let home = Home::from_env()?;
                let program = std::env::current_exe()?;
                enclo_api::connect::local(home.root(), &program)?;
                continue;
            }
            Err(e) if code_of(&e) == Code::NotFound => {
                return Err(coded(
                    Code::Unavailable,
                    format!("sandbox {id} was removed while the command ran"),
                ));
            }
            Err(e) => return Err(e),
        };
        let stdout = views::bytes_of(&output.stdout.head)?;
        let stderr = views::bytes_of(&output.stderr.head)?;
        if out_open && !stdout.is_empty() {
            out_open = out.write_all(&stdout).and_then(|()| out.flush()).is_ok();
        }
        if err_open && !stderr.is_empty() {
            err_open = err.write_all(&stderr).and_then(|()| err.flush()).is_ok();
        }
        at = Offsets {
            stdout: output.stdout.next,
            stderr: output.stderr.next,
        };
        let moved = !stdout.is_empty() || !stderr.is_empty();
        // With a result in hand, keep reading until both files are read to
        // the end.
        if let Some(result) = views::result_of(&output.exec) {
            if !moved {
                return Ok(match ended {
                    Some(_) => Followed::Interrupted(Some(result)),
                    None => Followed::Finished(result),
                });
            }
            continue;
        }
        match ended {
            None if INTERRUPTED.load(Ordering::Relaxed) => {
                client.signal(id.as_str(), number)?;
                ended = Some(Instant::now());
            }
            Some(at) if at.elapsed() >= Duration::from_secs(10) => {
                return Ok(Followed::Interrupted(None));
            }
            _ => {}
        }
    }
}

/// `enclo status`: where sandboxes run and what holds the daemon there. It
/// starts nothing: a daemon that is not running is reported as such.
fn status_command() -> Result<u8> {
    let home = Home::from_env()?;
    let socket = enclo_api::connect::run_dir(home.root()).join(enclo_api::connect::SOCKET);
    let endpoint = format!("unix://{}", socket.display());
    let running = enclo_api::connect::running(home.root())?;
    let (node, sandboxes) = match &running {
        Some(client) => (Some(client.node()?), Some(client.list()?)),
        None => (None, None),
    };
    let up = |sandboxes: &[enclo_api::types::Sandbox]| {
        sandboxes
            .iter()
            .filter(|s| !matches!(s.state, SandboxState::Stopped | SandboxState::Failed))
            .count()
    };
    if json_mode() {
        print_doc(&json!({
            "context": "local",
            "endpoint": endpoint,
            "client_version": env!("CARGO_PKG_VERSION"),
            "daemon": node.as_ref().map(|n| json!({
                "version": n.version, "pid": n.pid, "started_at": n.started_at,
            })),
            "sandboxes": sandboxes.as_ref().map(Vec::len),
            "running": sandboxes.as_deref().map(up),
            "committed_memory_mib": node.as_ref().map(|n| n.capacity.committed_memory_mib),
            "memory_mib": node.as_ref().map(|n| n.capacity.memory_mib),
        }));
        return Ok(0);
    }
    println!("context    local");
    println!("endpoint   {endpoint}");
    println!("client     {}", env!("CARGO_PKG_VERSION"));
    match (&node, &sandboxes) {
        (Some(node), Some(sandboxes)) => {
            println!(
                "daemon     {}, pid {}, up since {}",
                node.version, node.pid, node.started_at
            );
            println!("sandboxes  {}, {} running", sandboxes.len(), up(sandboxes));
            println!(
                "memory     {} of {} MiB committed",
                node.capacity.committed_memory_mib, node.capacity.memory_mib
            );
        }
        _ => println!("daemon     not running. The next command that needs it starts it"),
    }
    Ok(0)
}

/// `enclo node`: the host's capacity, what running sandboxes hold of it,
/// and the one size a sandbox's disk has.
fn node_command() -> Result<u8> {
    let (_, client) = connect()?;
    let node = client.node()?;
    if json_mode() {
        print_doc(&serde_json::to_value(&node)?);
        return Ok(0);
    }
    let c = &node.capacity;
    println!(
        "host       {} {}, {} cores, {} MiB",
        node.os, node.arch, c.host_cpus, c.host_memory_mib
    );
    println!(
        "vcpus      {} of {} committed, {} per core",
        c.committed_cpus,
        c.cpus,
        c.cpus / c.host_cpus.max(1)
    );
    println!(
        "memory     {} of {} MiB committed",
        c.committed_memory_mib, c.memory_mib
    );
    println!(
        "running    {} sandbox{}",
        c.running_sandboxes,
        if c.running_sandboxes == 1 { "" } else { "es" }
    );
    println!(
        "sandbox    at most {} vCPUs and {} MiB, by default {} and {} MiB",
        c.max_sandbox_cpus, c.max_sandbox_memory_mib, c.default_cpus, c.default_memory_mib
    );
    println!(
        "disk       {} MiB per sandbox, the one size there is; {} free",
        node.disk.sandbox_disk_mib,
        human_bytes(node.disk.free_bytes)
    );
    println!("images     {}", node.images.join(", "));
    println!("policies   {}", node.policies.join(", "));
    println!("daemon     {}, pid {}", node.version, node.pid);
    let failing: Vec<String> = node
        .health
        .checks
        .iter()
        .filter(|check| !check.ok)
        .map(|check| format!("{}: {}", check.name, check.detail))
        .collect();
    if failing.is_empty() {
        println!("health     ok");
        Ok(0)
    } else {
        println!("health     {}", failing.join("; "));
        Ok(EXIT_FAILURE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::State;

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn json_is_found_before_the_command_and_taken_out_where_it_is_not_parsed() {
        // A command that parses it keeps it.
        let (args, json) = take_json(&strings(&["exec", "dev", "--json", "ls"]));
        assert!(json);
        assert_eq!(args, strings(&["exec", "dev", "--json", "ls"]));
        // One that does not has it removed.
        let (args, json) = take_json(&strings(&["stop", "--json", "dev"]));
        assert!(json);
        assert_eq!(args, strings(&["stop", "dev"]));
        // After `--` it belongs to the command in the sandbox.
        let (args, json) = take_json(&strings(&["run", "--", "tool", "--json"]));
        assert!(!json);
        assert_eq!(args, strings(&["run", "--", "tool", "--json"]));
        // mcp and help take none, so theirs reaches their parser.
        let (args, json) = take_json(&strings(&["mcp", "--json"]));
        assert!(!json);
        assert_eq!(args, strings(&["mcp", "--json"]));
        // Every command but those two parses with it.
        for command in [
            &["new"][..],
            &["exec", "dev", "true"],
            &["run", "true"],
            &["push", "dev", "dir"],
            &["pull", "dev", "/x"],
            &["kill", "dev"],
            &["stop", "dev"],
            &["ls"],
            &["rm", "dev"],
            &["prune"],
            &["config"],
            &["doctor"],
            &["version"],
        ] {
            let mut words = strings(command);
            words.push("--json".to_owned());
            let (args, json) = take_json(&words);
            assert!(json, "{command:?}");
            assert!(parse(&args).is_ok(), "{command:?}: {:?}", parse(&args));
        }
    }

    #[test]
    fn a_failure_line_has_a_message_and_a_known_code() {
        let line = error_doc("sandbox x does not exist", Code::NotFound);
        assert_eq!(line["error"], "sandbox x does not exist");
        assert_eq!(line["error_code"], "not_found");
        assert_eq!(line.as_object().unwrap().len(), 2);
        let words: Vec<&str> = Code::ALL.iter().map(|code| code.as_str()).collect();
        let mut unique = words.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), words.len());
        assert!(
            words
                .iter()
                .all(|w| w.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
        );
        // The exec object of a failure has the 0.1.0 keys, the code and how
        // it ended, and nothing else.
        let doc = failed_exec_doc("no", Code::Unavailable);
        let mut keys: Vec<&String> = doc.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "duration_ms",
                "ended_by",
                "error",
                "error_code",
                "exec",
                "exit_code",
                "sandbox",
                "signal",
                "stderr",
                "stderr_truncated",
                "stdout",
                "stdout_truncated",
                "timed_out"
            ]
        );
    }

    #[test]
    fn errors_on_the_common_paths_carry_their_codes() {
        let code = |result: Result<()>| crate::error::code_of(&result.unwrap_err());
        assert_eq!(
            code(store::check_cpus_within(0, 8).map(|_| ())),
            Code::InvalidArgument
        );
        assert_eq!(
            code(store::check_cpus_within(9, 8).map(|_| ())),
            Code::InvalidArgument
        );
        assert_eq!(
            code(store::check_memory_within(64, 8192).map(|_| ())),
            Code::InvalidArgument
        );
        assert_eq!(
            code(crate::config::normalise("x.y", "1", 8, 8192).map(|_| ())),
            Code::NotSupported
        );
        assert_eq!(
            code(crate::push::check_guest_path("rel", "x")),
            Code::InvalidArgument
        );
        let tmp = crate::testing::TempDir::new("cli-codes");
        let home = Home::at(tmp.path());
        assert_eq!(
            code(store::resolve(&home, "sb_abcdefgh").map(|_| ())),
            Code::NotFound
        );
        assert_eq!(
            code(store::resolve(&home, "nobody").map(|_| ())),
            Code::NotFound
        );
        assert_eq!(
            code(store::resolve(&home, "Not!").map(|_| ())),
            Code::InvalidArgument
        );
    }

    #[test]
    fn the_stream_encoder_cuts_only_between_characters() {
        let mut lines = JsonLines::new("stdout");
        let crab = "\u{1f980}".as_bytes();
        // A character cut in two arrives whole in the second line.
        assert_eq!(
            lines.encode(&[b'a', crab[0], crab[1]], false),
            [json!({"type": "stdout", "data": "a"})]
        );
        assert_eq!(
            lines.encode(&crab[2..], false),
            [json!({"type": "stdout", "data": "\u{1f980}"})]
        );
        // Bytes that are not text go as base64.
        let got = lines.encode(&[0xff, 0xfe, b'x'], false);
        assert_eq!(
            got[0]["data_base64"],
            crate::base64::encode(&[0xff, 0xfe, b'x'])
        );
        // A start of a character with nothing after it is sent at the end.
        assert!(lines.encode(&crab[..1], false).is_empty());
        assert_eq!(lines.encode(&[], true).len(), 1);
    }

    #[test]
    fn stream_needs_json() {
        assert!(refused(&["exec", "dev", "--stream", "ls"]).contains("--stream goes with --json"));
        match parsed(&["exec", "dev", "--json", "--stream", "ls"]) {
            Invocation::Exec { json, stream, .. } => assert!(json && stream),
            other => panic!("{other:?}"),
        }
    }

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
    fn dial_stdio_can_be_held_to_one_login() {
        assert_eq!(
            parsed(&["dial-stdio"]),
            Invocation::DialStdio { user: None }
        );
        assert_eq!(
            parsed(&["dial-stdio", "--user", "HOST\\me"]),
            Invocation::DialStdio {
                user: Some("HOST\\me".to_owned())
            }
        );
        assert!(refused(&["dial-stdio", "extra"]).contains("takes no argument"));
        assert!(same_login("me", "me"));
        assert!(!same_login("", ""));
        assert!(!same_login("me", "you"));
        assert_eq!(same_login("HOST\\Me", "host\\me"), cfg!(windows));
    }

    #[test]
    fn status_node_uninstall_and_daemon_parse() {
        assert_eq!(parsed(&["status"]), Invocation::Status);
        assert_eq!(parsed(&["node"]), Invocation::Node);
        assert_eq!(
            parsed(&["uninstall", "--yes"]),
            Invocation::Uninstall { yes: true }
        );
        assert_eq!(
            parsed(&["daemon", "--home", "/h"]),
            Invocation::Daemon {
                check_config: false,
                home: Some("/h".to_owned()),
                system: None,
            }
        );
        assert!(refused(&["status", "now"]).contains("takes no argument"));
    }

    #[test]
    fn new_takes_its_options_in_any_form() {
        assert_eq!(
            parsed(&["new"]),
            Invocation::New {
                cpus: None,
                memory_mib: None,
                from: None,
                idle_timeout_secs: None,
                network: None,
                image: None,
                json: false,
                name: None,
                ttl_secs: None,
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
                "--json",
                "--idle-timeout",
                "15m",
                "--name",
                "dev-2",
                "--ttl",
                "4h"
            ]),
            Invocation::New {
                cpus: Some(4),
                memory_mib: Some(512),
                from: Some("current".to_owned()),
                idle_timeout_secs: Some(900),
                network: Some(Policy::None),
                image: None,
                json: true,
                name: Some("dev-2".to_owned()),
                ttl_secs: Some(4 * 3600),
            }
        );
        assert!(refused(&["new", "--ttl", "later"]).contains("--ttl"));
        assert_eq!(
            parsed(&["new", "--network", "open"]),
            Invocation::New {
                cpus: None,
                memory_mib: None,
                from: None,
                idle_timeout_secs: None,
                network: Some(Policy::Open),
                image: None,
                json: false,
                name: None,
                ttl_secs: None,
            }
        );
        assert!(refused(&["new", "--network", "lan"]).contains("--network"));
        assert!(refused(&["new", "--network", "none", "--no-network"]).contains("give one"));
        assert!(refused(&["new", "--name", "Dev"]).contains("--name"));
        assert!(refused(&["new", "--name", "current"]).contains("--name"));
        for (text, secs) in [("0", 0), ("3", 3), ("2h", 7200)] {
            match parsed(&["new", &format!("--idle-timeout={text}")]) {
                Invocation::New {
                    idle_timeout_secs, ..
                } => assert_eq!(idle_timeout_secs, Some(secs)),
                other => panic!("{other:?}"),
            }
        }
        assert!(refused(&["new", "--idle-timeout", "soon"]).contains("--idle-timeout"));
        assert!(refused(&["new", "--idle-timeout"]).contains("needs a value"));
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
                json: false,
                stream: false,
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
                json: false,
                stream: false,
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
            stream: false,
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
                network: Some(Policy::None),
                image: None,
                timeout_secs: Some(9),
                command: CommandLine::Shell("uname -a".to_owned()),
                push: None,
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
    fn stop_takes_ids_or_all_and_a_grace() {
        assert_eq!(
            parsed(&["stop", "sb_k3m9x2pq", "current"]),
            Invocation::Stop {
                targets: args(&["sb_k3m9x2pq", "current"]),
                all: false,
                grace_secs: 5
            }
        );
        assert_eq!(
            parsed(&["stop", "--all", "--grace", "0"]),
            Invocation::Stop {
                targets: Vec::new(),
                all: true,
                grace_secs: 0
            }
        );
        assert!(refused(&["stop"]).contains("or --all"));
        assert!(refused(&["stop", "--all", "current"]).contains("not both"));
        assert!(refused(&["stop", "current", "--grace", "-1"]).contains("--grace"));
        assert!(refused(&["stop", "current", "--grace", "601"]).contains("at most 600"));
    }

    #[test]
    fn kill_takes_an_id_and_a_number_or_all() {
        assert_eq!(
            parsed(&["kill", "current"]),
            Invocation::Kill {
                target: "current".to_owned(),
                exec: None,
                all: false
            }
        );
        assert_eq!(
            parsed(&["kill", "sb_k3m9x2pq", "12"]),
            Invocation::Kill {
                target: "sb_k3m9x2pq".to_owned(),
                exec: Some(12),
                all: false
            }
        );
        assert_eq!(
            parsed(&["kill", "current", "--all"]),
            Invocation::Kill {
                target: "current".to_owned(),
                exec: None,
                all: true
            }
        );
        assert!(refused(&["kill"]).contains("needs a sandbox id"));
        assert!(refused(&["kill", "current", "0"]).contains("exec number"));
        assert!(refused(&["kill", "current", "3", "--all"]).contains("not both"));
        assert!(refused(&["kill", "current", "3", "4"]).contains("at most one"));
    }

    #[test]
    fn a_state_reads_like_a_table_column() {
        assert_eq!(state_word(State::Running, 0), "running");
        assert_eq!(state_word(State::Running, 2), "running (2)");
        assert_eq!(state_word(State::Stopped, 0), "stopped");
        assert_eq!(state_word(State::Starting, 0), "starting");
        assert_eq!(state_word(State::Busy, 0), "busy");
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
        // The agent fills in the user's home, and the variables that go
        // with it.
        assert_eq!(command.cwd, "");
        assert!(command.env.is_empty());
        assert_eq!(command.user, "");
        assert_eq!(command.timeout_secs, 600);

        let command = command_spec(
            CommandLine::Argv(args(&["ls", "-la"])),
            Some(5),
            Some("/tmp".to_owned()),
            args(&["HOME=/tmp", "A=b"]),
        );
        assert_eq!(command.argv, ["ls", "-la"]);
        assert_eq!((command.cwd.as_str(), command.timeout_secs), ("/tmp", 5));
        // The caller's HOME is kept: the agent sets one only when it is
        // missing.
        assert_eq!(command.env, ["HOME=/tmp", "A=b"]);
    }

    #[test]
    fn the_usage_fits_on_one_screen() {
        assert!(
            USAGE.lines().count() <= 40,
            "{} lines",
            USAGE.lines().count()
        );
        for line in USAGE.lines() {
            assert!(line.chars().count() <= 80, "too wide: {line}");
        }
        for word in [
            "new", "exec", "run", "kill", "stop", "ls", "rm", "doctor", "setup", "mcp", "version",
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
        assert!(USAGE.contains(vm::IDLE_TIMEOUT_VAR));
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
