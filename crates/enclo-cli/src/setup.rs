//! `enclo setup`: connecting an agent harness to enclo.
//!
//! A harness learns about enclo by being told to start `enclo mcp` as an MCP
//! server. Each harness keeps that in a configuration file of its own, in a
//! format of its own, and each has a command that edits it. So this file
//! edits nothing: it runs `claude mcp add` and `codex mcp add` with the
//! absolute path of this binary, shows the commands it ran, and leaves the
//! harness's file to the harness.
//!
//! ```text
//! enclo setup                registers with every harness found on PATH
//! enclo setup claude-code    or with one
//! enclo setup --print        registers nothing, prints the commands
//! enclo setup --remove       takes the registration out again
//! ```
//!
//! Before it registers anything it runs the checks of `enclo doctor` and
//! stops if one fails, so a harness is never pointed at a runtime that
//! cannot boot a sandbox.
//!
//! The harness commands are started with an argument vector, never through
//! a shell. The lines printed for a person to copy are quoted for a shell,
//! which is a different thing.
//!
//! What this file leaves out: harnesses other than these two, for which
//! `--print` gives the JSON entry most of them take, and any scope but the
//! user's own. It never reads or writes a harness's configuration itself.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
#[cfg(test)]
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;

use crate::doctor;
use crate::home::Home;

/// The name the server is registered under.
const SERVER_NAME: &str = "enclo";
/// The argument that makes this binary an MCP server.
const SERVER_ARGUMENT: &str = "mcp";
/// How long a harness command may take. They edit one file.
const HARNESS_TIMEOUT: Duration = Duration::from_secs(60);

const EXIT_FAILURE: u8 = 1;
const EXIT_USAGE: u8 = 2;

const USAGE: &str = "\
enclo setup: connect an agent harness to enclo, by registering `enclo mcp`
as an MCP server through the harness's own command.

usage:
  enclo setup                 Claude Code and Codex, whichever are on PATH
  enclo setup claude-code     only Claude Code
  enclo setup codex           only Codex
  enclo setup --print         register nothing: print the commands, and the
                              JSON entry other harnesses take
  enclo setup --remove        take the registration out again

Registering first runs the checks of `enclo doctor` and stops if one fails.
Start a new session of the harness afterwards: it loads its tools at start.
";

/// A harness this command knows how to register with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harness {
    ClaudeCode,
    Codex,
}

impl Harness {
    pub const ALL: [Harness; 2] = [Harness::ClaudeCode, Harness::Codex];

    /// The word that names it on the command line.
    fn parse(word: &str) -> Option<Harness> {
        match word {
            "claude-code" | "claude" => Some(Harness::ClaudeCode),
            "codex" => Some(Harness::Codex),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "Claude Code",
            Harness::Codex => "Codex",
        }
    }

    /// The program that is its command line.
    fn program(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "claude",
            Harness::Codex => "codex",
        }
    }

    /// The arguments that register `<enclo> mcp` with it. `carried` is the
    /// environment the server must be started with.
    ///
    /// Checked against `claude mcp add --help` of Claude Code 2.1 and
    /// `codex mcp add --help` of Codex 0.172.
    fn add(self, enclo: &str, carried: &[(String, String)]) -> Vec<String> {
        let mut args: Vec<String> = match self {
            // The user scope makes it available in every project. The
            // default scope is the one project the command was run in.
            Harness::ClaudeCode => vec!["mcp", "add", "--scope", "user", SERVER_NAME],
            Harness::Codex => vec!["mcp", "add", SERVER_NAME],
        }
        .into_iter()
        .map(str::to_owned)
        .collect();
        // After the name. Claude's `-e` takes any number of values, so one
        // put before the name would swallow the name as a value.
        let flag = match self {
            Harness::ClaudeCode => "-e",
            Harness::Codex => "--env",
        };
        for (key, value) in carried {
            args.push(flag.to_owned());
            args.push(format!("{key}={value}"));
        }
        args.extend(["--", enclo, SERVER_ARGUMENT].map(str::to_owned));
        args
    }

    /// The arguments that take the registration out again.
    fn remove(self) -> Vec<String> {
        match self {
            Harness::ClaudeCode => vec!["mcp", "remove", "--scope", "user", SERVER_NAME],
            Harness::Codex => vec!["mcp", "remove", SERVER_NAME],
        }
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    /// Whether a failed `add` failed because the name is taken. Codex
    /// replaces an entry of the same name, and Claude Code refuses.
    fn says_already_there(self, output: &str) -> bool {
        self == Harness::ClaudeCode && output.contains("already exists")
    }

    /// Whether a `remove` found nothing to remove. Claude Code reports that
    /// as a failure, and Codex as a success.
    fn says_not_there(self, output: &str) -> bool {
        output.contains("No MCP server named")
    }
}

/// What one run of `enclo setup` was asked to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Register,
    Print,
    Remove,
    Help,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Plan {
    action: Action,
    /// The one harness that was named. `None` means every one.
    only: Option<Harness>,
}

impl Plan {
    fn harnesses(&self) -> Vec<Harness> {
        match self.only {
            Some(harness) => vec![harness],
            None => Harness::ALL.to_vec(),
        }
    }
}

fn parse(args: &[String]) -> Result<Plan, String> {
    let mut plan = Plan {
        action: Action::Register,
        only: None,
    };
    for arg in args {
        let action = match arg.as_str() {
            "--print" => Action::Print,
            "--remove" => Action::Remove,
            "--help" | "-h" => {
                plan.action = Action::Help;
                return Ok(plan);
            }
            word => {
                let Some(harness) = Harness::parse(word) else {
                    return Err(if word.starts_with('-') {
                        format!("`enclo setup` has no option {word}")
                    } else {
                        format!(
                            "`enclo setup` does not know the harness {word:?}. It knows claude-code and codex"
                        )
                    });
                };
                if plan.only.is_some_and(|named| named != harness) {
                    return Err(
                        "`enclo setup` takes one harness, or none for all of them".to_owned()
                    );
                }
                plan.only = Some(harness);
                continue;
            }
        };
        if plan.action != Action::Register && plan.action != action {
            return Err("`enclo setup` takes --print or --remove, not both".to_owned());
        }
        plan.action = action;
    }
    Ok(plan)
}

/// How a harness command ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ran {
    pub success: bool,
    /// What it printed, stdout first and then stderr.
    pub output: String,
}

thread_local! {
    /// What was done for each harness, as name, action and command, for
    /// `--json`.
    static DONE: std::cell::RefCell<Vec<(&'static str, &'static str, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn record(harness: &'static str, action: &'static str, command: String) {
    DONE.with(|done| done.borrow_mut().push((harness, action, command)));
}

/// Everything `enclo setup` needs from outside, so the tests can stand in
/// for the harnesses, the doctor and the terminal.
struct Deps<'a> {
    /// The absolute path of this binary.
    enclo: &'a str,
    /// The environment the registered server must be started with.
    carried: &'a [(String, String)],
    /// Finds a harness's program on PATH.
    find: &'a dyn Fn(&str) -> Option<PathBuf>,
    /// Runs a harness command.
    run: &'a mut dyn FnMut(&Path, &[String]) -> io::Result<Ran>,
    /// Runs the doctor's checks, printing each, and says whether all passed.
    doctor: &'a mut dyn FnMut(&mut dyn Write) -> bool,
    out: &'a mut dyn Write,
}

/// One argument as a person would type it in a shell.
fn quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// A command as a line to copy into a shell.
fn command_line(program: &str, args: &[String]) -> String {
    let mut line = quote(program);
    for arg in args {
        line.push(' ');
        line.push_str(&quote(arg));
    }
    line
}

/// The entry for a harness that takes its MCP servers as JSON. Written key
/// by key, so the keys come in the order people expect, which is not the
/// alphabetical one `serde_json` would give them.
fn json_entry(enclo: &str, carried: &[(String, String)]) -> String {
    let text = |text: &str| json!(text).to_string();
    let mut server = format!(
        r#""command":{},"args":[{}]"#,
        text(enclo),
        text(SERVER_ARGUMENT)
    );
    if !carried.is_empty() {
        let env: Vec<String> = carried
            .iter()
            .map(|(key, value)| format!("{}:{}", text(key), text(value)))
            .collect();
        server.push_str(&format!(r#","env":{{{}}}"#, env.join(",")));
    }
    format!(r#"{{"mcpServers":{{{}:{{{server}}}}}}}"#, text(SERVER_NAME))
}

/// Writes the lines of a harness's output, indented under what ran.
fn show_output(out: &mut dyn Write, output: &str) -> io::Result<()> {
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let line: String = line.chars().filter(|c| !c.is_control()).collect();
        writeln!(out, "    {line}")?;
    }
    Ok(())
}

/// Runs one harness command and prints it, as the record of what was done
/// to the harness's configuration.
fn run_shown(deps: &mut Deps, program: &Path, name: &str, args: &[String]) -> io::Result<Ran> {
    let ran = match (deps.run)(program, args) {
        Ok(ran) => ran,
        Err(err) => Ran {
            success: false,
            output: format!("could not run {}: {err}", program.display()),
        },
    };
    writeln!(deps.out, "  ran: {}", command_line(name, args))?;
    Ok(ran)
}

fn register(plan: Plan, deps: &mut Deps) -> io::Result<u8> {
    let wanted = plan.harnesses();
    let found: Vec<(Harness, Option<PathBuf>)> = wanted
        .iter()
        .map(|&harness| (harness, (deps.find)(harness.program())))
        .collect();

    if found.iter().any(|(_, program)| program.is_some()) {
        writeln!(deps.out, "Checking that this machine can run a sandbox:")?;
        if !(deps.doctor)(deps.out) {
            writeln!(
                deps.out,
                "\nNothing was registered, because a harness would be pointed at sandboxes \
                 that cannot start. Fix the check that failed and run `enclo setup` again."
            )?;
            return Ok(EXIT_FAILURE);
        }
        writeln!(deps.out)?;
    }

    let mut registered = Vec::new();
    let mut failed = false;
    for (harness, program) in found {
        let name = harness.program();
        let add = harness.add(deps.enclo, deps.carried);
        writeln!(deps.out, "{}:", harness.name())?;
        let Some(program) = program else {
            record(harness.name(), "skipped", command_line(name, &add));
            writeln!(
                deps.out,
                "  `{name}` is not on PATH, so it was skipped. Once it is installed, run:\n    {}",
                command_line(name, &add)
            )?;
            // Asked for by name and not there is a failure. Not there
            // among "all of them" is only something to mention.
            failed |= plan.only.is_some();
            continue;
        };
        let mut ran = run_shown(deps, &program, name, &add)?;
        if !ran.success && harness.says_already_there(&ran.output) {
            // The entry may name an older path of this binary, so it is
            // replaced, not kept.
            writeln!(
                deps.out,
                "  it was registered before, so that entry is replaced:"
            )?;
            let removed = run_shown(deps, &program, name, &harness.remove())?;
            if removed.success {
                ran = run_shown(deps, &program, name, &add)?;
            } else {
                ran = removed;
            }
        }
        if ran.success {
            record(harness.name(), "registered", command_line(name, &add));
            writeln!(deps.out, "  registered.")?;
            registered.push(harness.name());
        } else {
            record(harness.name(), "failed", command_line(name, &add));
            failed = true;
            writeln!(deps.out, "  it failed, and said:")?;
            show_output(deps.out, &ran.output)?;
            writeln!(
                deps.out,
                "  To register by hand, run:\n    {}",
                command_line(name, &add)
            )?;
        }
    }

    writeln!(deps.out)?;
    if registered.is_empty() {
        writeln!(
            deps.out,
            "Nothing was registered. `enclo setup --print` shows the commands, and the JSON \
             entry for a harness that is not listed here."
        )?;
        return Ok(EXIT_FAILURE);
    }
    writeln!(
        deps.out,
        "Start a new session of {} to use enclo there: a harness loads its tools when a \
         session starts.",
        registered.join(" and ")
    )?;
    Ok(if failed { EXIT_FAILURE } else { 0 })
}

fn remove(plan: Plan, deps: &mut Deps) -> io::Result<u8> {
    let mut failed = false;
    for harness in plan.harnesses() {
        let name = harness.program();
        let args = harness.remove();
        writeln!(deps.out, "{}:", harness.name())?;
        let Some(program) = (deps.find)(name) else {
            record(harness.name(), "skipped", command_line(name, &args));
            writeln!(
                deps.out,
                "  `{name}` is not on PATH, so there is nothing to remove."
            )?;
            continue;
        };
        let ran = run_shown(deps, &program, name, &args)?;
        if harness.says_not_there(&ran.output) {
            record(harness.name(), "absent", command_line(name, &args));
            writeln!(deps.out, "  enclo was not registered there.")?;
        } else if ran.success {
            record(harness.name(), "removed", command_line(name, &args));
            writeln!(deps.out, "  removed.")?;
        } else {
            record(harness.name(), "failed", command_line(name, &args));
            failed = true;
            writeln!(deps.out, "  it failed, and said:")?;
            show_output(deps.out, &ran.output)?;
            writeln!(
                deps.out,
                "  To remove by hand, run:\n    {}",
                command_line(name, &args)
            )?;
        }
    }
    writeln!(
        deps.out,
        "\nA session that is already open keeps the enclo tools until it ends. Sandboxes are \
         not touched: `enclo ls` lists them."
    )?;
    Ok(if failed { EXIT_FAILURE } else { 0 })
}

fn print(plan: Plan, deps: &mut Deps) -> io::Result<u8> {
    writeln!(deps.out, "Nothing was registered. To do it by hand:\n")?;
    let sizes: Vec<&str> = deps
        .carried
        .iter()
        .filter(|(key, _)| SIZE_VARS.contains(&key.as_str()))
        .map(|(key, _)| key.as_str())
        .collect();
    if !sizes.is_empty() {
        writeln!(
            deps.out,
            "Carried from this shell: {}. A value carried here wins over `enclo config`. Run \
             `enclo setup` again without the variable to stop carrying it.\n",
            sizes.join(", ")
        )?;
    }
    for harness in plan.harnesses() {
        let command = command_line(harness.program(), &harness.add(deps.enclo, deps.carried));
        record(harness.name(), "print", command.clone());
        writeln!(deps.out, "{}:\n  {}", harness.name(), command)?;
    }
    writeln!(
        deps.out,
        "Any other harness that takes its MCP servers as JSON:\n  {}",
        json_entry(deps.enclo, deps.carried)
    )?;
    writeln!(
        deps.out,
        "\nTo tell an agent when to use the sandboxes, add this to CLAUDE.md or\n\
         AGENTS.md:\n\n{}",
        crate::guide::AGENT_GUIDE
    )?;
    writeln!(
        deps.out,
        "For Codex to call the tools without asking each time, add this line to the\n\
         [mcp_servers.enclo] table in ~/.codex/config.toml:\n\n  {}",
        crate::guide::CODEX_APPROVAL
    )?;
    Ok(0)
}

fn execute(plan: Plan, deps: &mut Deps) -> io::Result<u8> {
    match plan.action {
        Action::Help => {
            write!(deps.out, "{USAGE}")?;
            Ok(0)
        }
        Action::Print => print(plan, deps),
        Action::Remove => remove(plan, deps),
        Action::Register => register(plan, deps),
    }
}

/// The absolute path a harness should start this binary by.
fn own_path() -> Result<String> {
    let path = env::current_exe().context("locating the enclo binary")?;
    if !path.is_absolute() {
        bail!(
            "the path of the enclo binary, {}, is not absolute, so a harness could not \
             start it from another directory",
            path.display()
        );
    }
    path.into_os_string().into_string().map_err(|path| {
        anyhow!(
            "the path of the enclo binary, {}, is not valid UTF-8, and a harness's \
             configuration cannot hold it",
            Path::new(&path).display()
        )
    })
}

/// Makes a path from the environment absolute and turns it into text.
fn absolute(name: &str, value: &OsStr, cwd: &Path) -> Result<String> {
    let path = Path::new(value);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    path.into_os_string().into_string().map_err(|_| {
        anyhow!("{name} is not valid UTF-8, and a harness's configuration cannot hold it")
    })
}

/// The environment the registered server needs to find the same sandboxes
/// and the same runtime as this command did.
///
/// A harness starts its servers with its own environment, and Codex with
/// little of that. So an `ENCLO_HOME` that is not the default has to be
/// written into the registration, or the server would look in `~/.enclo`
/// and find nothing. With the default home nothing is carried, and the
/// command registered is the plain `<enclo> mcp`.
fn carried_env(
    enclo_home: Option<&OsStr>,
    enclo_dist: Option<&OsStr>,
    user_home: Option<&OsStr>,
    cwd: &Path,
) -> Result<Vec<(String, String)>> {
    let set = |value: Option<&OsStr>| value.filter(|value| !value.is_empty()).map(OsStr::to_owned);
    let mut carried = Vec::new();
    if let Some(home) = set(enclo_home) {
        let home = absolute("ENCLO_HOME", &home, cwd)?;
        let default = set(user_home).map(|user| Path::new(&user).join(".enclo"));
        if default.as_deref() != Some(Path::new(&home)) {
            carried.push(("ENCLO_HOME".to_owned(), home));
        }
    }
    if let Some(dist) = set(enclo_dist) {
        carried.push(("ENCLO_DIST".to_owned(), absolute("ENCLO_DIST", &dist, cwd)?));
    }
    Ok(carried)
}

/// The variables that size a sandbox, carried into the registration when
/// they are set, so a harness's sandboxes get them however it starts its
/// servers. Each is checked first: a registration that would fail on every
/// tool call is refused now.
const SIZE_VARS: [&str; 3] = [
    crate::store::CPUS_VAR,
    crate::store::MEMORY_VAR,
    crate::vm::IDLE_TIMEOUT_VAR,
];

fn carried_sizes(values: [Option<&OsStr>; 3]) -> Result<Vec<(String, String)>> {
    let mut carried = Vec::new();
    for (name, value) in SIZE_VARS.iter().zip(values) {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            continue;
        };
        let text = value.to_string_lossy().into_owned();
        let valid = match *name {
            crate::store::CPUS_VAR => text
                .parse::<u8>()
                .ok()
                .and_then(|cpus| crate::store::check_cpus(cpus).ok())
                .is_some(),
            crate::store::MEMORY_VAR => text
                .parse::<u32>()
                .ok()
                .and_then(|mib| crate::store::check_memory(mib).ok())
                .is_some(),
            _ => crate::units::parse_duration_secs(&text).is_ok(),
        };
        if !valid {
            bail!(
                "{name} is {text:?}, which a sandbox cannot use, so it was not registered. Fix \
                 it or unset it, and run `enclo setup` again"
            );
        }
        carried.push(((*name).to_owned(), text));
    }
    Ok(carried)
}

/// Finds an executable file called `program` in the directories of `path`.
/// On Windows the name may also end in any extension `PATHEXT` lists, as
/// npm's `claude.cmd` does, and the first match in a directory wins.
fn find_on_path(program: &str, path: &OsStr) -> Option<PathBuf> {
    let names = program_names(program);
    env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| {
            fs::metadata(candidate).is_ok_and(|meta| meta.is_file() && is_executable(&meta))
        })
}

/// The file names `program` may have: itself on Unix, and on Windows itself
/// with each extension of `PATHEXT` after it, `.COM;.EXE;.BAT;.CMD` when
/// that is not set.
fn program_names(program: &str) -> Vec<String> {
    if cfg!(unix) {
        return vec![program.to_owned()];
    }
    let extensions = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    extensions
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(|extension| format!("{program}{}", extension.to_ascii_lowercase()))
        .collect()
}

/// Whether a file may be run: an execute bit on Unix. On Windows whatever
/// is a file counts, and the name the caller looks for carries the
/// extension.
fn is_executable(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
    #[cfg(windows)]
    return {
        let _ = meta;
        true
    };
}

/// Runs a harness command to its end and collects what it printed. A command
/// that outlasts `timeout` is killed and counts as failed.
fn run_command(program: &Path, args: &[String], timeout: Duration) -> io::Result<Ran> {
    let mut child = Command::new(program)
        .args(args)
        // A harness that stops to ask something gets no answer, not a
        // terminal to wait on.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Both pipes are drained while the command runs, so one that prints a
    // lot does not block on a full pipe.
    let drain = |stream: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut stream) = stream {
                let _ = stream.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let mut output = String::from_utf8_lossy(&stdout.join().unwrap_or_default()).into_owned();
    output.push_str(&String::from_utf8_lossy(&stderr.join().unwrap_or_default()));
    if status.is_none() {
        output.push_str(&format!(
            "\nit was still running after {}s and was stopped",
            timeout.as_secs()
        ));
    }
    Ok(Ran {
        success: status.is_some_and(|status| status.success()),
        output,
    })
}

/// `enclo setup`.
pub fn run(args: &[String]) -> ExitCode {
    let plan = match parse(args) {
        Ok(plan) => plan,
        Err(message) => {
            eprintln!("enclo: {message}\nRun `enclo setup --help` for the usage.");
            if crate::cli::json_mode() {
                println!(
                    "{}",
                    serde_json::json!({ "error": message, "error_code": "invalid_argument" })
                );
            }
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let outcome = (|| -> Result<u8> {
        let enclo = own_path()?;
        let cwd = env::current_dir().context("finding the working directory")?;
        let mut carried = carried_env(
            env::var_os("ENCLO_HOME").as_deref(),
            env::var_os("ENCLO_DIST").as_deref(),
            env::var_os("HOME").as_deref(),
            &cwd,
        )?;
        let sizes = SIZE_VARS.map(env::var_os);
        carried.extend(carried_sizes([
            sizes[0].as_deref(),
            sizes[1].as_deref(),
            sizes[2].as_deref(),
        ])?);
        let path = env::var_os("PATH").unwrap_or_default();
        let json = crate::cli::json_mode();
        // With --json the text goes to stderr, and stdout gets the document.
        let mut out: Box<dyn Write> = if json {
            Box::new(io::stderr().lock())
        } else {
            Box::new(io::stdout().lock())
        };
        let mut deps = Deps {
            enclo: &enclo,
            carried: &carried,
            find: &|program| find_on_path(program, &path),
            run: &mut |program, args| run_command(program, args, HARNESS_TIMEOUT),
            doctor: &mut |out| match Home::from_env() {
                Ok(home) => {
                    match doctor::repair_hypervisor(&home) {
                        doctor::Repair::Nothing => {}
                        doctor::Repair::Signed(shim) => {
                            let _ = writeln!(
                                out,
                                "  The shim at {} had lost the hypervisor entitlement, so it \
                                 was signed again.",
                                shim.display()
                            );
                        }
                        doctor::Repair::Failed { why, command } => {
                            let _ = writeln!(
                                out,
                                "  The shim has lost the hypervisor entitlement and could not \
                                 be signed again ({why}). This command does it:\n    {command}"
                            );
                        }
                    }
                    doctor::run(&home, &mut |check| {
                        let _ = writeln!(out, "  {}", check.line());
                        if let Some(note) = check.note_line() {
                            let _ = writeln!(out, "  {note}");
                        }
                        let _ = out.flush();
                    })
                }
                Err(err) => {
                    let _ = writeln!(out, "  FAIL  home: {err:#}");
                    false
                }
            },
            out: &mut out,
        };
        let status = execute(plan, &mut deps)?;
        // The text is out before the document.
        drop(out);
        if json {
            let harnesses: Vec<serde_json::Value> = DONE.with(|done| {
                done.borrow()
                    .iter()
                    .map(|(name, action, command)| {
                        serde_json::json!({ "name": name, "action": action, "command": command })
                    })
                    .collect()
            });
            let entry: serde_json::Value =
                serde_json::from_str(&json_entry(&enclo, &carried)).unwrap_or_default();
            println!(
                "{}",
                serde_json::json!({
                    "harnesses": harnesses,
                    "entry": entry,
                    "ok": status == 0,
                    "guide": crate::guide::AGENT_GUIDE,
                    "codex_approval": crate::guide::CODEX_APPROVAL,
                })
            );
        }
        Ok(status)
    })();
    match outcome {
        Ok(status) => ExitCode::from(status),
        Err(err) => {
            eprintln!("enclo: {err:#}");
            if crate::cli::json_mode() {
                println!(
                    "{}",
                    serde_json::json!({
                        "error": format!("{err:#}"),
                        "error_code": crate::error::code_of(&err).as_str(),
                    })
                );
            }
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::testing::TempDir;

    const ENCLO: &str = "/Users/me/.enclo/bin/enclo";

    fn args(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A machine for `execute` to act on: which harnesses are installed,
    /// whether the doctor passes, and what each harness command answers.
    struct Machine {
        installed: Vec<Harness>,
        healthy: bool,
        /// Looked up by the command line. Anything not listed succeeds.
        answers: Vec<(&'static str, bool, &'static str)>,
        carried: Vec<(String, String)>,
    }

    impl Machine {
        fn with(installed: &[Harness]) -> Machine {
            Machine {
                installed: installed.to_vec(),
                healthy: true,
                answers: Vec::new(),
                carried: Vec::new(),
            }
        }

        /// Runs `enclo setup <words>`. Returns the exit status, what was
        /// printed, and the commands that were run, in order. The doctor
        /// shows up among them as the line `doctor`.
        fn setup(&self, words: &[&str]) -> (u8, String, Vec<String>) {
            let plan = parse(&args(words)).unwrap();
            let log = RefCell::new(Vec::new());
            let mut out = Vec::new();
            // An answer is used once, so a command run twice can fail the
            // first time and succeed the second.
            let answers = RefCell::new(self.answers.clone());
            let status = execute(
                plan,
                &mut Deps {
                    enclo: ENCLO,
                    carried: &self.carried,
                    find: &|program| {
                        self.installed
                            .iter()
                            .find(|harness| harness.program() == program)
                            .map(|_| PathBuf::from(format!("/opt/bin/{program}")))
                    },
                    run: &mut |program, args| {
                        let name = program.file_name().unwrap().to_str().unwrap();
                        assert_eq!(program, Path::new(&format!("/opt/bin/{name}")));
                        let line = command_line(name, args);
                        log.borrow_mut().push(line.clone());
                        let mut answers = answers.borrow_mut();
                        Ok(
                            match answers.iter().position(|(command, _, _)| *command == line) {
                                Some(at) => {
                                    let (_, success, output) = answers.remove(at);
                                    Ran {
                                        success,
                                        output: output.to_owned(),
                                    }
                                }
                                None => Ran {
                                    success: true,
                                    output: "done\n".to_owned(),
                                },
                            },
                        )
                    },
                    doctor: &mut |out| {
                        log.borrow_mut().push("doctor".to_owned());
                        let mark = if self.healthy { "ok   " } else { "FAIL " };
                        writeln!(out, "  {mark} boot: a line from the doctor").unwrap();
                        self.healthy
                    },
                    out: &mut out,
                },
            )
            .unwrap();
            (status, String::from_utf8(out).unwrap(), log.into_inner())
        }
    }

    const CLAUDE_ADD: &str = "claude mcp add --scope user enclo -- /Users/me/.enclo/bin/enclo mcp";
    const CODEX_ADD: &str = "codex mcp add enclo -- /Users/me/.enclo/bin/enclo mcp";
    const CLAUDE_REMOVE: &str = "claude mcp remove --scope user enclo";
    const CODEX_REMOVE: &str = "codex mcp remove enclo";

    #[test]
    fn the_arguments_choose_an_action_and_a_harness() {
        let plan = |words: &[&str]| parse(&args(words)).unwrap();
        assert_eq!(
            plan(&[]),
            Plan {
                action: Action::Register,
                only: None
            }
        );
        assert_eq!(
            plan(&["claude-code"]),
            Plan {
                action: Action::Register,
                only: Some(Harness::ClaudeCode)
            }
        );
        assert_eq!(plan(&["claude"]).only, Some(Harness::ClaudeCode));
        assert_eq!(
            plan(&["codex", "--print"]),
            Plan {
                action: Action::Print,
                only: Some(Harness::Codex)
            }
        );
        assert_eq!(
            plan(&["--remove", "codex"]),
            Plan {
                action: Action::Remove,
                only: Some(Harness::Codex)
            }
        );
        assert_eq!(
            plan(&["--remove"]),
            Plan {
                action: Action::Remove,
                only: None
            }
        );
        assert_eq!(plan(&["--print", "--print"]).action, Action::Print);
        assert_eq!(plan(&["codex", "codex"]).only, Some(Harness::Codex));
        assert_eq!(plan(&["--help"]).action, Action::Help);
        assert_eq!(plan(&["codex", "-h", "--bogus"]).action, Action::Help);

        let refused = |words: &[&str]| parse(&args(words)).unwrap_err();
        assert!(refused(&["cursor"]).contains("does not know the harness \"cursor\""));
        assert!(refused(&["--force"]).contains("no option --force"));
        assert!(refused(&["codex", "claude-code"]).contains("one harness"));
        assert!(refused(&["--print", "--remove"]).contains("not both"));
    }

    #[test]
    fn the_harness_commands_are_the_documented_ones() {
        assert_eq!(
            command_line("claude", &Harness::ClaudeCode.add(ENCLO, &[])),
            CLAUDE_ADD
        );
        assert_eq!(
            command_line("codex", &Harness::Codex.add(ENCLO, &[])),
            CODEX_ADD
        );
        assert_eq!(
            command_line("claude", &Harness::ClaudeCode.remove()),
            CLAUDE_REMOVE
        );
        assert_eq!(
            command_line("codex", &Harness::Codex.remove()),
            CODEX_REMOVE
        );
        // The path and the word `mcp` are two arguments after a `--`, so no
        // path, whatever is in it, is read as an option or split in two.
        let odd = "/Users/my name/it's/enclo";
        let add = Harness::Codex.add(odd, &[]);
        assert_eq!(add[add.len() - 3..], ["--", odd, "mcp"]);
        assert_eq!(
            command_line("codex", &add),
            r"codex mcp add enclo -- '/Users/my name/it'\''s/enclo' mcp"
        );
    }

    #[test]
    fn a_home_that_is_not_the_default_travels_with_the_registration() {
        let carried = vec![
            ("ENCLO_HOME".to_owned(), "/srv/enclo home".to_owned()),
            ("ENCLO_DIST".to_owned(), "/srv/dist".to_owned()),
        ];
        // After the name: Claude's `-e` would take a name that followed it
        // for one more variable.
        assert_eq!(
            command_line("claude", &Harness::ClaudeCode.add(ENCLO, &carried)),
            "claude mcp add --scope user enclo -e 'ENCLO_HOME=/srv/enclo home' \
             -e ENCLO_DIST=/srv/dist -- /Users/me/.enclo/bin/enclo mcp"
        );
        assert_eq!(
            command_line("codex", &Harness::Codex.add(ENCLO, &carried)),
            "codex mcp add enclo --env 'ENCLO_HOME=/srv/enclo home' --env ENCLO_DIST=/srv/dist \
             -- /Users/me/.enclo/bin/enclo mcp"
        );
        assert_eq!(
            json_entry(ENCLO, &carried),
            r#"{"mcpServers":{"enclo":{"command":"/Users/me/.enclo/bin/enclo","args":["mcp"],"env":{"ENCLO_HOME":"/srv/enclo home","ENCLO_DIST":"/srv/dist"}}}}"#
        );
    }

    #[test]
    fn the_size_variables_are_carried_when_set_and_valid() {
        let os = |text: &'static str| Some(OsStr::new(text));
        assert!(carried_sizes([None, None, None]).unwrap().is_empty());
        assert!(carried_sizes([os(""), os(""), os("")]).unwrap().is_empty());
        assert_eq!(
            carried_sizes([os("1"), os("1024"), os("30m")]).unwrap(),
            [
                ("ENCLO_CPUS".to_owned(), "1".to_owned()),
                ("ENCLO_MEMORY_MIB".to_owned(), "1024".to_owned()),
                ("ENCLO_IDLE_TIMEOUT_SECS".to_owned(), "30m".to_owned()),
            ]
        );
        for bad in [
            [os("many"), None, None],
            [None, os("2GiB"), None],
            [None, None, os("soon")],
            [os("0"), None, None],
        ] {
            let err = format!("{:#}", carried_sizes(bad).unwrap_err());
            assert!(err.contains("run `enclo setup` again"), "{err}");
        }
    }

    // Unix paths and programs.
    #[cfg(unix)]
    #[test]
    fn only_what_differs_from_the_default_is_carried() {
        let os = |text: &'static str| Some(OsStr::new(text));
        let cwd = Path::new("/work");
        let carried = |home, dist| carried_env(home, dist, os("/Users/me"), cwd).unwrap();
        assert!(carried(None, None).is_empty());
        assert!(carried(os(""), os("")).is_empty());
        assert!(carried(os("/Users/me/.enclo"), None).is_empty());
        assert_eq!(
            carried(os("/tmp/x"), None),
            [("ENCLO_HOME".to_owned(), "/tmp/x".to_owned())]
        );
        // Relative paths mean something else to a harness started elsewhere.
        assert_eq!(
            carried(os("homes/a"), os("dist")),
            [
                ("ENCLO_HOME".to_owned(), "/work/homes/a".to_owned()),
                ("ENCLO_DIST".to_owned(), "/work/dist".to_owned())
            ]
        );
        // With no HOME there is no default to compare with.
        assert_eq!(carried_env(os("/a"), None, None, cwd).unwrap().len(), 1);
    }

    #[test]
    fn the_json_entry_is_the_generic_one() {
        assert_eq!(
            json_entry(ENCLO, &[]),
            r#"{"mcpServers":{"enclo":{"command":"/Users/me/.enclo/bin/enclo","args":["mcp"]}}}"#
        );
        let parsed: serde_json::Value = serde_json::from_str(&json_entry(ENCLO, &[])).unwrap();
        assert_eq!(
            parsed,
            json!({ "mcpServers": { "enclo": { "command": ENCLO, "args": ["mcp"] } } })
        );
    }

    #[test]
    fn arguments_are_quoted_for_a_person_to_copy() {
        assert_eq!(quote("plain-word_1.2/x:y=z"), "plain-word_1.2/x:y=z");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("two words"), "'two words'");
        assert_eq!(quote("$HOME"), "'$HOME'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote("a;b"), "'a;b'");
    }

    #[test]
    fn setup_checks_the_machine_then_registers_with_every_harness_found() {
        let machine = Machine::with(&Harness::ALL);
        let (status, out, ran) = machine.setup(&[]);
        assert_eq!(status, 0, "{out}");
        // The doctor first, then one command for each harness.
        assert_eq!(ran, ["doctor", CLAUDE_ADD, CODEX_ADD]);
        assert!(out.contains("a line from the doctor"), "{out}");
        assert!(
            out.contains(&format!("Claude Code:\n  ran: {CLAUDE_ADD}\n  registered.")),
            "{out}"
        );
        assert!(
            out.contains(&format!("Codex:\n  ran: {CODEX_ADD}\n  registered.")),
            "{out}"
        );
        assert!(
            out.trim_end().ends_with(
                "Start a new session of Claude Code and Codex to use enclo there: a harness \
                 loads its tools when a session starts."
            ),
            "{out}"
        );
    }

    #[test]
    fn a_named_harness_is_the_only_one_touched() {
        let machine = Machine::with(&Harness::ALL);
        let (status, out, ran) = machine.setup(&["codex"]);
        assert_eq!(
            (status, ran),
            (0, vec!["doctor".to_owned(), CODEX_ADD.to_owned()])
        );
        assert!(!out.contains("Claude"), "{out}");
        let (_, _, ran) = machine.setup(&["claude-code"]);
        assert_eq!(ran, ["doctor", CLAUDE_ADD]);
    }

    #[test]
    fn nothing_is_registered_when_the_doctor_fails() {
        let mut machine = Machine::with(&Harness::ALL);
        machine.healthy = false;
        let (status, out, ran) = machine.setup(&[]);
        assert_eq!(status, 1);
        assert_eq!(ran, ["doctor"]);
        assert!(out.contains("FAIL  boot"), "{out}");
        assert!(out.contains("Nothing was registered"), "{out}");
        assert!(!out.contains("ran:"), "{out}");
    }

    #[test]
    fn a_harness_that_is_not_installed_is_said_so_and_setup_carries_on() {
        let machine = Machine::with(&[Harness::Codex]);
        let (status, out, ran) = machine.setup(&[]);
        assert_eq!(status, 0, "{out}");
        assert_eq!(ran, ["doctor", CODEX_ADD]);
        assert!(
            out.contains("Claude Code:\n  `claude` is not on PATH, so it was skipped."),
            "{out}"
        );
        assert!(out.contains(&format!("run:\n    {CLAUDE_ADD}\n")), "{out}");
        assert!(out.contains("Start a new session of Codex to use"), "{out}");

        // Asked for by name, its absence is the outcome.
        let (status, out, ran) = machine.setup(&["claude-code"]);
        assert_eq!(status, 1);
        assert!(ran.is_empty(), "{ran:?}");
        assert!(out.contains("`claude` is not on PATH") && out.contains("Nothing was registered"));
    }

    #[test]
    fn with_no_harness_installed_nothing_runs_and_setup_fails() {
        let machine = Machine::with(&[]);
        let (status, out, ran) = machine.setup(&[]);
        assert_eq!(status, 1);
        // Not even the doctor, which boots a VM to no purpose here.
        assert!(ran.is_empty(), "{ran:?}");
        assert!(out.contains("`claude` is not on PATH") && out.contains("`codex` is not on PATH"));
        assert!(out.contains("enclo setup --print"), "{out}");
    }

    #[test]
    fn a_command_that_fails_shows_its_output_and_the_manual_command() {
        let mut machine = Machine::with(&Harness::ALL);
        machine.answers = vec![(
            CLAUDE_ADD,
            false,
            "error: config is locked\n\x1b[31mtry later\n",
        )];
        let (status, out, ran) = machine.setup(&[]);
        assert_eq!(status, 1);
        // The other harness is still registered.
        assert_eq!(ran, ["doctor", CLAUDE_ADD, CODEX_ADD]);
        assert!(
            out.contains(&format!(
                "  ran: {CLAUDE_ADD}\n  it failed, and said:\n    error: config is locked\n    \
                 [31mtry later\n  To register by hand, run:\n    {CLAUDE_ADD}\n"
            )),
            "{out}"
        );
        assert!(out.contains("Start a new session of Codex to use"), "{out}");
    }

    #[test]
    fn an_entry_claude_already_has_is_replaced() {
        let mut machine = Machine::with(&[Harness::ClaudeCode]);
        machine.answers = vec![(
            CLAUDE_ADD,
            false,
            "MCP server enclo already exists in user config\n",
        )];
        let (status, out, ran) = machine.setup(&[]);
        assert_eq!(status, 0, "{out}");
        assert_eq!(ran, ["doctor", CLAUDE_ADD, CLAUDE_REMOVE, CLAUDE_ADD]);
        assert!(
            out.contains("it was registered before, so that entry is replaced"),
            "{out}"
        );
        assert!(
            out.contains("registered.") && !out.contains("it failed"),
            "{out}"
        );
    }

    #[test]
    fn print_registers_nothing_and_shows_both_commands_and_the_json() {
        let machine = Machine::with(&[]);
        let (status, out, ran) = machine.setup(&["--print"]);
        assert_eq!(status, 0);
        assert!(ran.is_empty(), "{ran:?}");
        assert_eq!(
            out,
            format!(
                "Nothing was registered. To do it by hand:\n\n\
                 Claude Code:\n  {CLAUDE_ADD}\n\
                 Codex:\n  {CODEX_ADD}\n\
                 Any other harness that takes its MCP servers as JSON:\n  \
                 {{\"mcpServers\":{{\"enclo\":{{\"command\":\
                 \"/Users/me/.enclo/bin/enclo\",\"args\":[\"mcp\"]}}}}}}\n\n\
                 To tell an agent when to use the sandboxes, add this to CLAUDE.md or\n\
                 AGENTS.md:\n\n{}\n\
                 For Codex to call the tools without asking each time, add this line to the\n\
                 [mcp_servers.enclo] table in ~/.codex/config.toml:\n\n  {}\n",
                crate::guide::AGENT_GUIDE,
                crate::guide::CODEX_APPROVAL
            )
        );
        assert!(
            out.lines()
                .all(|line| line.chars().count() <= 80 || line.contains("mcp"))
        );
        let (_, out, _) = machine.setup(&["--print", "codex"]);
        assert!(out.contains(CODEX_ADD) && !out.contains("claude"), "{out}");
    }

    #[test]
    fn remove_runs_the_remove_commands_and_needs_no_doctor() {
        let mut machine = Machine::with(&Harness::ALL);
        let (status, out, ran) = machine.setup(&["--remove"]);
        assert_eq!(status, 0, "{out}");
        assert_eq!(ran, [CLAUDE_REMOVE, CODEX_REMOVE]);
        assert!(
            out.contains(&format!("Claude Code:\n  ran: {CLAUDE_REMOVE}\n  removed.")),
            "{out}"
        );
        assert!(out.contains("Sandboxes are not touched"), "{out}");

        // Not being registered is not a failure, whichever way the harness
        // reports it.
        machine.answers = vec![
            (
                CLAUDE_REMOVE,
                false,
                "No MCP server named \"enclo\" in user scope\n",
            ),
            (CODEX_REMOVE, true, "No MCP server named 'enclo' found.\n"),
        ];
        let (status, out, _) = machine.setup(&["--remove"]);
        assert_eq!(status, 0, "{out}");
        assert_eq!(
            out.matches("enclo was not registered there.").count(),
            2,
            "{out}"
        );

        machine.answers = vec![(CODEX_REMOVE, false, "error: cannot write config.toml\n")];
        let (status, out, ran) = machine.setup(&["--remove", "codex"]);
        assert_eq!((status, ran), (1, vec![CODEX_REMOVE.to_owned()]));
        assert!(out.contains("cannot write config.toml"), "{out}");
        assert!(
            out.contains(&format!("To remove by hand, run:\n    {CODEX_REMOVE}")),
            "{out}"
        );

        let (status, out, ran) = Machine::with(&[]).setup(&["--remove"]);
        assert_eq!(status, 0);
        assert!(ran.is_empty() && out.contains("nothing to remove"), "{out}");
    }

    #[test]
    fn help_prints_the_usage_and_does_nothing() {
        let (status, out, ran) = Machine::with(&Harness::ALL).setup(&["--help"]);
        assert_eq!(status, 0);
        assert!(ran.is_empty());
        assert_eq!(out, USAGE);
        assert!(USAGE.lines().count() <= 16);
        assert!(USAGE.lines().all(|line| line.chars().count() <= 80));
        for word in [
            "claude-code",
            "codex",
            "--print",
            "--remove",
            "enclo doctor",
            "new session",
        ] {
            assert!(USAGE.contains(word), "{word}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_a_program_is_found_by_its_extension() {
        let tmp = TempDir::new("setup-pathext");
        fs::write(tmp.path().join("claude.cmd"), b"@echo off\r\n").unwrap();
        fs::write(tmp.path().join("codex"), b"no extension, not run").unwrap();
        let path = env::join_paths([tmp.path()]).unwrap();
        let found = find_on_path("claude", &path).unwrap();
        assert!(
            found
                .to_string_lossy()
                .to_lowercase()
                .ends_with("claude.cmd"),
            "{found:?}"
        );
        assert_eq!(find_on_path("codex", &path), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_program_is_found_on_path_only_if_it_can_be_run() {
        let tmp = TempDir::new("setup-path");
        let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
        fs::create_dir_all(first.join("claude")).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(second.join("claude"), b"#!/bin/sh\n").unwrap();
        fs::write(second.join("codex"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(second.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(second.join("codex"), fs::Permissions::from_mode(0o644)).unwrap();

        let path = env::join_paths([Path::new(""), &tmp.path().join("missing"), &first, &second]);
        let path = path.unwrap();
        // The directory called `claude` in the first entry is passed over.
        assert_eq!(find_on_path("claude", &path), Some(second.join("claude")));
        // Not executable, so not a program.
        assert_eq!(find_on_path("codex", &path), None);
        assert_eq!(find_on_path("claude", OsStr::new("")), None);
    }

    // Unix paths and programs.
    #[cfg(unix)]
    #[test]
    fn a_harness_command_is_run_without_a_shell_and_its_output_collected() {
        let sh = Path::new("/bin/sh");
        let ran = run_command(
            sh,
            &args(&["-c", "echo out; echo err >&2; exit 3"]),
            Duration::from_secs(20),
        );
        let ran = ran.unwrap();
        assert!(!ran.success);
        assert_eq!(ran.output, "out\nerr\n");

        // An argument reaches the program as it is: nothing expands it.
        let echo = run_command(
            Path::new("/bin/echo"),
            &args(&["$HOME; `id` *"]),
            Duration::from_secs(20),
        );
        assert_eq!(
            echo.unwrap(),
            Ran {
                success: true,
                output: "$HOME; `id` *\n".to_owned()
            }
        );

        // More output than a pipe holds does not block it.
        let big = run_command(
            sh,
            &args(&["-c", "head -c 300000 /dev/zero | tr '\\0' x"]),
            Duration::from_secs(20),
        );
        assert_eq!(big.unwrap().output.len(), 300_000);

        assert!(
            run_command(
                Path::new("/nonexistent/claude"),
                &[],
                Duration::from_secs(1)
            )
            .is_err()
        );
    }

    // Unix paths and programs.
    #[cfg(unix)]
    #[test]
    fn a_harness_command_that_hangs_is_stopped() {
        let started = Instant::now();
        let ran = run_command(
            Path::new("/bin/sleep"),
            &args(&["30"]),
            Duration::from_millis(200),
        );
        let ran = ran.unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!ran.success);
        assert!(ran.output.contains("was stopped"), "{}", ran.output);
    }
}
