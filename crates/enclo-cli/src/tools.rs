//! The tools the MCP server offers: `run`, `create`, `write_file`,
//! `read_file`, `list`, `remove` and `stop`.
//!
//! Each tool is a short function over the rest of the crate: `store` for the
//! sandboxes, `exec` for commands, `transfer` for files. What this file adds
//! is what a model needs and a person at a terminal does not:
//!
//! - a sandbox of the session's own, created the first time a call leaves
//!   `sandbox` out, so the first thing a model does can be `run`,
//! - a bounded wait. A harness ends a tool call after a fixed time, so `run`
//!   waits [`RUN_WAIT`] and then says the command is still running. The
//!   model calls again with the `exec_id` and gets the output that came
//!   after what it has already seen,
//! - results as text of a bounded size, each naming the sandbox it is about,
//! - a way out of a command that should not go on, which is `stop`. Without
//!   it one mistake would hold a sandbox until the command's timeout.
//!
//! A sandbox is named by its id and by nothing else. The command line's word
//! `current` is refused: it means the last sandbox a person made at their
//! terminal, which is never one this server made, and a model that writes it
//! means its own.
//!
//! Everything a tool needs from the machine goes through [`Backend`], so the
//! tests run every tool against a stand-in and boot nothing. [`Local`] is
//! the real one.
//!
//! What this file leaves out: the JSON-RPC around a tool call, which is
//! `mcp.rs`, and any cleaning up. Sandboxes outlive the server on purpose,
//! and so does a command that is still running when the server exits.
//!
//! Everything that comes out of a guest is untrusted here. Output is cut to
//! a size and turned into text with invalid bytes replaced. A file's reply
//! is parsed strictly. No id and no path is ever built from it.

use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};

use crate::cli::human_bytes;
use crate::exec::{self, Busy, CommandSpec, ExecResult, Offsets, Progress, Request, Status};
use crate::home::{Dist, Home};
use crate::id::SandboxId;
use crate::output::{Window, cap_middle};
use crate::store::{self, CreateOptions, Info, Meta};
use crate::transfer;

/// How long one call waits for a command. Codex ends a tool call after 60
/// seconds, so this leaves room for the boot and the answer.
pub const RUN_WAIT: Duration = Duration::from_secs(45);
/// The most a command started by `run` may take, however often it is waited
/// for. Longer than this is a service, and processes do not outlive a call.
pub const MAX_TIMEOUT_SECS: u64 = 3600;
/// How much of each output stream one result carries. In bytes, so in
/// characters it is this or a little less.
const OUTPUT_CAP: usize = 30_000;
/// How much of a failed transfer's error output is passed on.
const ERROR_CAP: usize = 2_000;
/// The label of a sandbox this server made, kept in its `meta.json`.
const LABEL: &str = "mcp";
/// How long a call that found its sandbox busy waits before it looks again.
const BUSY_PAUSE: Duration = Duration::from_millis(50);
/// How many commands the server remembers its place in. A sandbox keeps the
/// files of its last 20, so this covers a dozen busy sandboxes.
const MAX_TRACKED: usize = 256;

/// The largest sandbox the machine takes, and the size of one that asks for
/// none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_cpus: u8,
    pub max_memory_mib: u32,
    pub default_cpus: u8,
    pub default_memory_mib: u32,
}

/// What the tools need from the machine. The methods mirror the functions of
/// `store` and `exec` they stand for.
pub trait Backend: Send + Sync {
    fn create(&self, options: &CreateOptions) -> Result<Meta>;
    /// Whether there is a sandbox with this id.
    fn exists(&self, id: &SandboxId) -> Result<bool>;
    /// Reads nothing from disk: `tools/list` asks for it.
    fn limits(&self) -> Limits;
    fn list(&self) -> Result<Vec<Info>>;
    fn remove(&self, id: &SandboxId, force: bool) -> Result<()>;
    /// Starts the commands and returns the exec's number without waiting.
    /// The error is an [`exec::Busy`] when the sandbox is running another.
    fn start(&self, id: &SandboxId, request: &Request) -> Result<u64>;
    /// Waits for an exec until `deadline` and returns what it wrote past
    /// `from`, each stream cut to `max_bytes`.
    fn wait(
        &self,
        id: &SandboxId,
        exec: u64,
        from: Offsets,
        deadline: Instant,
        max_bytes: usize,
    ) -> Result<Progress>;
    /// Ends the command running in a sandbox.
    fn stop(&self, id: &SandboxId) -> Result<bool>;
}

/// The sandboxes of this machine, under `ENCLO_HOME`.
///
/// It holds nothing. The home and the dist are looked up on every call, which
/// costs a few `stat` calls, so the server starts on a machine with no
/// install and works as soon as there is one.
pub struct Local;

impl Local {
    fn home() -> Result<Home> {
        Home::from_env()
    }
}

impl Backend for Local {
    fn create(&self, options: &CreateOptions) -> Result<Meta> {
        let home = Local::home()?;
        let dist = Dist::find(&home)?;
        store::create(&home, &dist, options)
    }

    fn exists(&self, id: &SandboxId) -> Result<bool> {
        Ok(Local::home()?.sandbox(id).meta().is_file())
    }

    fn limits(&self) -> Limits {
        let (max_cpus, max_memory_mib) = (store::max_cpus(), store::max_memory_mib());
        Limits {
            max_cpus,
            max_memory_mib,
            // What `store::create` will use, so the schema states the size a
            // sandbox really gets when ENCLO_CPUS or ENCLO_MEMORY_MIB is
            // set. A value it would refuse cannot be shown as a default, so
            // the schema falls back and `create` is the one to say why.
            default_cpus: store::default_cpus().unwrap_or(store::DEFAULT_CPUS.min(max_cpus)),
            default_memory_mib: store::default_memory_mib()
                .unwrap_or(store::DEFAULT_MEMORY_MIB.min(max_memory_mib)),
        }
    }

    fn list(&self) -> Result<Vec<Info>> {
        store::list(&Local::home()?)
    }

    fn remove(&self, id: &SandboxId, force: bool) -> Result<()> {
        store::remove(&Local::home()?, id, force)
    }

    fn start(&self, id: &SandboxId, request: &Request) -> Result<u64> {
        let home = Local::home()?;
        let dist = Dist::find(&home)?;
        exec::start(&home, &dist, id, request)
    }

    fn wait(
        &self,
        id: &SandboxId,
        exec: u64,
        from: Offsets,
        deadline: Instant,
        max_bytes: usize,
    ) -> Result<Progress> {
        exec::wait_with_output(&Local::home()?, id, exec, from, deadline, max_bytes)
    }

    fn stop(&self, id: &SandboxId) -> Result<bool> {
        exec::stop(&Local::home()?, id)
    }
}

/// What a tool call answers with: one or more blocks of text, and whether
/// the tool itself failed. A command that exits with a failure status is
/// not a failure of the tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub blocks: Vec<String>,
    pub is_error: bool,
}

impl Reply {
    fn text(text: impl Into<String>) -> Reply {
        Reply {
            blocks: vec![text.into()],
            is_error: false,
        }
    }

    fn error(text: impl Into<String>) -> Reply {
        Reply {
            blocks: vec![text.into()],
            is_error: true,
        }
    }
}

/// A command the server has reported on, and how far.
struct Tracked {
    sandbox: SandboxId,
    exec: u64,
    /// Where the next report starts in the two output files.
    next: Offsets,
    finished: bool,
    /// Set while a call is waiting on it. Two calls reading from the same
    /// place would each be given the same output.
    waiting: bool,
    /// Set when the model was last told it is still running, and so has not
    /// seen how it ended.
    unread: bool,
    /// When its timeout stops it, for a command this server started.
    ends: Option<Instant>,
}

#[derive(Default)]
struct State {
    /// The sandbox used when a call names none.
    session: Option<SandboxId>,
    /// Oldest first.
    execs: Vec<Tracked>,
}

impl State {
    fn tracked(&mut self, id: &SandboxId, exec: u64) -> Option<&mut Tracked> {
        self.execs
            .iter_mut()
            .find(|t| t.sandbox == *id && t.exec == exec)
    }
}

/// The tools, with the little they remember between calls.
pub struct Tools<B> {
    backend: B,
    wait: Duration,
    state: Mutex<State>,
}

/// The arguments of one call, read with the checks a model's input needs.
struct Args<'a> {
    map: &'a Map<String, Value>,
}

impl<'a> Args<'a> {
    /// Refuses an argument the tool does not have. A misspelt `timeout`
    /// that was quietly ignored would be worse than an error.
    fn allow(&self, names: &[&str]) -> Result<()> {
        for key in self.map.keys() {
            if !names.contains(&key.as_str()) {
                bail!(
                    "there is no argument `{}`. The arguments are: {}",
                    shown(key),
                    names.join(", ")
                );
            }
        }
        Ok(())
    }

    /// An argument that was sent. A JSON null counts as left out.
    fn get(&self, key: &str) -> Option<&'a Value> {
        self.map.get(key).filter(|value| !value.is_null())
    }

    fn text(&self, key: &str) -> Result<Option<&'a str>> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => bail!("`{key}` must be a string"),
        }
    }

    fn need_text(&self, key: &str) -> Result<&'a str> {
        self.text(key)?
            .ok_or_else(|| anyhow!("`{key}` is required"))
    }

    /// A whole number that is not negative. Digits in a string are taken
    /// too, since models sometimes quote a number.
    fn number(&self, key: &str) -> Result<Option<u64>> {
        let number = match self.get(key) {
            None => return Ok(None),
            Some(Value::Number(number)) => number.as_u64().or_else(|| {
                number
                    .as_f64()
                    .filter(|f| f.fract() == 0.0 && (0.0..9e15).contains(f))
                    .map(|f| f as u64)
            }),
            Some(Value::String(text)) if text.len() <= 18 => text.parse().ok(),
            Some(_) => None,
        };
        number
            .map(Some)
            .ok_or_else(|| anyhow!("`{key}` must be a whole number that is not negative"))
    }

    fn flag(&self, key: &str) -> Result<Option<bool>> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Bool(flag)) => Ok(Some(*flag)),
            Some(_) => bail!("`{key}` must be true or false"),
        }
    }
}

/// Text from a model, made safe to repeat in a message: short, on one line.
fn shown(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(60).collect()
}

/// How many bytes at the end of `bytes` are the start of a UTF-8 character
/// whose rest is missing. Zero when the bytes end between characters, or
/// with something that could never become one.
pub fn incomplete_suffix(bytes: &[u8]) -> usize {
    // A character is at most four bytes, so the first byte of a cut one is
    // among the last three.
    for back in 1..=bytes.len().min(3) {
        let byte = bytes[bytes.len() - back];
        if byte & 0xC0 == 0x80 {
            continue;
        }
        let needed = match byte {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => 1,
        };
        return if needed > back { back } else { 0 };
    }
    0
}

/// Moves the cuts of a window off the middle of UTF-8 characters, so a cut
/// never shows up as a replacement character that was not in the output.
///
/// Where the middle was left out, the halves of a character on either side
/// join what was left out. And while the command is still running, a
/// character whose last bytes have not been written yet is held back: the
/// window ends before it, and the next one starts with it.
fn tidy(window: &mut Window, running: bool) {
    if window.omitted > 0 {
        let cut = incomplete_suffix(&window.head);
        window.head.truncate(window.head.len() - cut);
        let orphans = window
            .tail
            .iter()
            .take(3)
            .take_while(|&&b| b & 0xC0 == 0x80)
            .count();
        window.tail.drain(..orphans);
        window.omitted += (cut + orphans) as u64;
    }
    if running {
        let last = if window.omitted > 0 {
            &mut window.tail
        } else {
            &mut window.head
        };
        let cut = incomplete_suffix(last);
        last.truncate(last.len() - cut);
        window.end -= cut as u64;
    }
}

/// A duration for a sentence: `0.3s`, `12.0s`, `4m 05s`.
fn seconds(ms: u64) -> String {
    if ms < 60_000 {
        format!("{}.{}s", ms / 1000, ms % 1000 / 100)
    } else {
        format!("{}m {:02}s", ms / 60_000, ms % 60_000 / 1000)
    }
}

/// The time left until `ends`, for a sentence: `about 40s`, `about 9m 20s`.
fn left(ends: Instant) -> String {
    let secs = ends.saturating_duration_since(Instant::now()).as_secs();
    if secs < 60 {
        format!("about {secs}s")
    } else {
        format!("about {}m {:02}s", secs / 60, secs % 60)
    }
}

/// A count of vCPUs for a sentence.
fn vcpus(count: u8) -> String {
    format!("{count} vCPU{}", if count == 1 { "" } else { "s" })
}

/// Adds one output stream to a report, under a line that names it.
/// `running` says the command has not ended, so more may follow.
fn section(text: &mut String, name: &str, when: &str, window: &Window, running: bool) {
    if window.is_empty() {
        return;
    }
    text.push_str(&format!("\n{name}{when}:\n{}", window.to_text()));
    if !text.ends_with('\n') {
        text.push('\n');
        if running {
            // The line break above is this report's, not the command's. A
            // reader who joins this output to the next call's has to know.
            text.push_str(&format!(
                "(The last line of {name} is not finished: the next call's {name} goes on in \
                 the middle of that line.)\n"
            ));
        }
    }
    if window.omitted > 0 {
        text.push_str(&format!(
            "({} bytes in the middle of {name} were left out of this result. To see all of \
             it, send the output to a file in the sandbox and read the part that matters.)\n",
            window.omitted
        ));
    }
}

impl<B: Backend> Tools<B> {
    /// `wait` is how long one call waits for a command: [`RUN_WAIT`], or
    /// less in a test.
    pub fn new(backend: B, wait: Duration) -> Tools<B> {
        Tools {
            backend,
            wait,
            state: Mutex::new(State::default()),
        }
    }

    #[cfg(test)]
    pub(crate) fn backend(&self) -> &B {
        &self.backend
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Every change to the state is one assignment, so a thread that
        // panicked while holding the lock left it in order.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Runs the tool `name`. `None` means there is no such tool.
    pub fn call(&self, name: &str, arguments: &Map<String, Value>) -> Option<Reply> {
        let args = Args { map: arguments };
        let outcome = match name {
            "run" => self.run(&args),
            "create" => self.create(&args),
            "write_file" => self.write_file(&args),
            "read_file" => self.read_file(&args),
            "list" => self.list(&args),
            "remove" => self.remove(&args),
            "stop" => self.stop(&args),
            _ => return None,
        };
        Some(outcome.unwrap_or_else(|err| Reply::error(format!("{name} failed: {err:#}"))))
    }

    /// What `tools/list` answers, with this machine's limits in the schema.
    pub fn definitions(&self) -> Value {
        definitions(self.backend.limits())
    }

    /// Turns what a model sent as a sandbox into the id of one that exists.
    /// `argument` is the name of the argument it came in. The messages are
    /// for a model: they name tools, not commands of the command line.
    fn named(&self, text: &str, argument: &str) -> Result<SandboxId> {
        // Every tool but `remove` has a sandbox to fall back on.
        let or_omit = match argument {
            "sandbox" => ", or leave `sandbox` out to use this session's sandbox",
            _ => "",
        };
        if text == store::CURRENT {
            bail!(
                "`current` does not name a sandbox here. Pass the id of one for `{argument}`, \
                 which the list tool shows{or_omit}"
            );
        }
        let id = SandboxId::parse(text).map_err(|_| {
            anyhow!(
                "{:?} is not a sandbox id. An id looks like sb_k3m9x2pq, and the list tool \
                 shows the ones there are. Pass one for `{argument}`{or_omit}",
                shown(text)
            )
        })?;
        if !self.backend.exists(&id)? {
            bail!("sandbox {id} does not exist. The list tool shows the ones that do");
        }
        Ok(id)
    }

    /// The sandbox a call is for, and a line for the model when that
    /// sandbox was made just now.
    fn target(&self, named: Option<&str>) -> Result<(SandboxId, Option<String>)> {
        if let Some(text) = named {
            return Ok((self.named(text, "sandbox")?, None));
        }
        // Held across the create, so two first calls arriving together end
        // up in one sandbox and not in two.
        let mut state = self.state();
        let lost = match &state.session {
            Some(id) if self.backend.exists(id).unwrap_or(false) => {
                return Ok((id.clone(), None));
            }
            other => other.clone(),
        };
        let options = CreateOptions {
            label: Some(LABEL.to_owned()),
            ..CreateOptions::default()
        };
        let id = SandboxId::parse(&self.backend.create(&options)?.id)?;
        state.session = Some(id.clone());
        let note = match lost {
            Some(old) => format!(
                "This session's sandbox {old} no longer exists, so sandbox {id} was created \
                 in its place. It starts empty."
            ),
            None => format!("Created sandbox {id} for this session."),
        };
        Ok((id, Some(note)))
    }

    /// Starts a request. When the sandbox is busy it waits for it until
    /// `patience` runs out, and then explains the busy sandbox in terms of
    /// what the model can do about it.
    ///
    /// The waiting is for calls a harness sends side by side: three files
    /// read at once, or a file written while a short command still runs.
    /// A sandbox takes them one at a time, and each should work, not two of
    /// three fail. It is not for a command the model has already been told
    /// is still running. That one may run for an hour, so the answer comes
    /// at once and names the exec to wait for, or to stop.
    ///
    /// Returns the exec's number, and a line for the model when a command
    /// it was told is still running turns out to have ended unseen.
    fn start(
        &self,
        id: &SandboxId,
        request: &Request,
        patience: Instant,
    ) -> Result<(u64, Option<String>)> {
        loop {
            match self.backend.start(id, request) {
                Ok(exec) => return Ok((exec, self.ended_unseen(id, exec))),
                Err(err) if err.downcast_ref::<Busy>().is_none() => return Err(err),
                Err(_) => {}
            }
            // The newest command of that sandbox this server knows to be
            // unfinished, and whether a call is still waiting on it. With
            // no call waiting, the model was told it is still running.
            let known = self
                .state()
                .execs
                .iter()
                .rev()
                .find(|t| t.sandbox == *id && !t.finished)
                .map(|t| (t.exec, t.waiting, t.ends));
            match known {
                // It may have ended since the model was told, with nobody
                // asking. Then something else holds the sandbox.
                Some((exec, false, _)) if self.has_ended(id, exec) => {}
                Some((exec, false, ends)) => bail!(
                    "sandbox {id} is still running exec {exec}, and a sandbox runs one command \
                     at a time. Call run with sandbox \"{id}\" and exec_id {exec} to wait for \
                     it, call stop with sandbox \"{id}\" to end it now, or use another \
                     sandbox.{}",
                    match ends {
                        Some(ends) => format!(" Its timeout ends it in {}.", left(ends)),
                        None => String::new(),
                    }
                ),
                _ if Instant::now() + BUSY_PAUSE < patience => thread::sleep(BUSY_PAUSE),
                Some((exec, true, _)) => bail!(
                    "sandbox {id} is still running exec {exec}, and a sandbox runs one command \
                     at a time. Try again when the call that waits for it has returned, call \
                     stop with sandbox \"{id}\" to end it now, or use another sandbox"
                ),
                // Started by something other than this server.
                None => bail!(
                    "sandbox {id} is running another command, and a sandbox runs one command \
                     at a time. Try again when it has finished, call stop with sandbox \
                     \"{id}\" to end it now, or use another sandbox"
                ),
            }
        }
    }

    /// Called when exec `started` has just been started in a sandbox. Any
    /// earlier command there has ended, or the sandbox would have been busy.
    /// If the model was last told one of them is still running, it has not
    /// seen how that one ended, and a sandbox only keeps its last few
    /// results. So the model is told now, once, where to find it.
    fn ended_unseen(&self, id: &SandboxId, started: u64) -> Option<String> {
        let mut state = self.state();
        let mut unseen = Vec::new();
        for tracked in &mut state.execs {
            if tracked.sandbox == *id && tracked.exec != started && !tracked.waiting {
                tracked.finished = true;
                if std::mem::take(&mut tracked.unread) {
                    unseen.push(tracked.exec);
                }
            }
        }
        if unseen.is_empty() {
            return None;
        }
        let lines: Vec<String> = unseen
            .iter()
            .map(|exec| {
                format!(
                    "Exec {exec} of sandbox {id}, last reported as still running, has finished. \
                     Call run with sandbox \"{id}\" and exec_id {exec} for its exit code and \
                     the rest of its output. A sandbox keeps the results of its last {} commands.",
                    exec::KEEP_EXECS
                )
            })
            .collect();
        Some(lines.join("\n"))
    }

    /// Looks once, without waiting and without reading any output, whether
    /// a command the server believes to be running has ended, and remembers
    /// it if so. Its place in the output is left alone, so a later call
    /// with its exec_id still gets what nobody has seen yet.
    fn has_ended(&self, id: &SandboxId, exec: u64) -> bool {
        let looked = self
            .backend
            .wait(id, exec, Offsets::default(), Instant::now(), 0);
        // An exec that cannot be looked at any more is over as well.
        let ended = looked.map_or(true, |progress| progress.result.is_some());
        if ended {
            if let Some(tracked) = self.state().tracked(id, exec) {
                tracked.finished = true;
            }
        }
        ended
    }

    fn run(&self, args: &Args) -> Result<Reply> {
        args.allow(&["command", "sandbox", "cwd", "timeout_seconds", "exec_id"])?;
        let begun = Instant::now();
        let deadline = begun + self.wait;

        // With an exec_id the call is a second look at a command that is
        // already running, and whatever else was sent is not used.
        if let Some(exec) = args.number("exec_id")? {
            if exec == 0 {
                bail!("`exec_id` must be the number an earlier run call returned");
            }
            let id = match args.text("sandbox")? {
                Some(text) => self.named(text, "sandbox")?,
                None => self.state().session.clone().ok_or_else(|| {
                    anyhow!("`sandbox` is required with `exec_id`: this session has no sandbox yet")
                })?,
            };
            return self.report(&id, exec, deadline, None, None);
        }

        let line = args.need_text("command")?;
        if line.trim().is_empty() {
            bail!("`command` is empty");
        }
        let mut command = CommandSpec::shell(line);
        if let Some(timeout) = args.number("timeout_seconds")? {
            if timeout == 0 || timeout > MAX_TIMEOUT_SECS {
                bail!("`timeout_seconds` must be between 1 and {MAX_TIMEOUT_SECS}, got {timeout}");
            }
            command.timeout_secs = timeout;
        }
        if let Some(cwd) = args.text("cwd")? {
            if !cwd.starts_with('/') {
                bail!(
                    "`cwd` must be an absolute path in the sandbox, got {:?}",
                    shown(cwd)
                );
            }
            command.cwd = cwd.to_owned();
        }
        let timeout = Duration::from_secs(command.timeout_secs);
        let request = Request::one(command);
        // Before a sandbox is made for it, so a bad command costs nothing.
        request.check()?;

        let (id, note) = self.target(args.text("sandbox")?)?;
        let (exec, unseen) = self.start(&id, &request, deadline)?;
        let note = match (note, unseen) {
            (Some(note), Some(unseen)) => Some(format!("{note}\n{unseen}")),
            (note, unseen) => note.or(unseen),
        };
        // The timeout counts from when the command starts in the guest,
        // which is a boot after now. Close enough for "about".
        self.report(&id, exec, deadline, Some(Instant::now() + timeout), note)
    }

    /// Waits for an exec and describes how far it got since the last look.
    /// `started` is when the exec's timeout ends it, for one this call has
    /// just started, and `None` for a second look at one that was running.
    fn report(
        &self,
        id: &SandboxId,
        exec: u64,
        deadline: Instant,
        started: Option<Instant>,
        note: Option<String>,
    ) -> Result<Reply> {
        let again = started.is_none();
        // Whether this exec is one the server already knows the place of.
        let (from, known) = {
            let mut state = self.state();
            match state.tracked(id, exec) {
                Some(tracked) if tracked.waiting => bail!(
                    "another call is already waiting for exec {exec} of sandbox {id}. Wait \
                     for that call to return"
                ),
                Some(tracked) => {
                    tracked.waiting = true;
                    (tracked.next, true)
                }
                None => {
                    if state.execs.len() >= MAX_TRACKED {
                        // Room is made by forgetting a command that is over
                        // if there is one, since nothing more comes of it.
                        let oldest = state.execs.iter().position(|t| t.finished);
                        state.execs.remove(oldest.unwrap_or(0));
                    }
                    state.execs.push(Tracked {
                        sandbox: id.clone(),
                        exec,
                        next: Offsets::default(),
                        finished: false,
                        waiting: true,
                        unread: false,
                        ends: started,
                    });
                    (Offsets::default(), false)
                }
            }
        };

        let waited = self.backend.wait(id, exec, from, deadline, OUTPUT_CAP);
        let mut state = self.state();
        let mut progress = match waited {
            Ok(progress) => progress,
            Err(err) => {
                if again && !known {
                    // A number the model made up, most likely. Nothing was
                    // learned about it, so nothing is remembered.
                    state
                        .execs
                        .retain(|t| !(t.sandbox == *id && t.exec == exec));
                } else if let Some(tracked) = state.tracked(id, exec) {
                    // The place in its output is kept, so a call that
                    // succeeds later repeats nothing.
                    tracked.waiting = false;
                }
                return Err(err);
            }
        };
        let running = progress.result.is_none();
        tidy(&mut progress.stdout, running);
        tidy(&mut progress.stderr, running);
        // The sandbox may have been removed by another call meanwhile.
        let mut ends = None;
        if let Some(tracked) = state.tracked(id, exec) {
            tracked.waiting = false;
            tracked.finished = !running;
            tracked.unread = running;
            tracked.next = Offsets {
                stdout: progress.stdout.end,
                stderr: progress.stderr.end,
            };
            ends = tracked.ends;
        }
        drop(state);

        let mut text = String::new();
        if let Some(note) = note {
            text.push_str(&note);
            text.push('\n');
        }
        // Only a command this server has reported on before has a "last
        // call". One it first hears of now is shown from its start.
        let failed = self.describe(&mut text, id, exec, &progress, known, ends);
        Ok(Reply {
            blocks: vec![text],
            is_error: failed,
        })
    }

    /// Writes the report of one look at an exec. `again` says that an
    /// earlier call already reported on it, so the output here is only what
    /// came since. `ends` is when the exec's timeout stops it, if this
    /// server knows. Returns whether enclo itself failed, as opposed to the
    /// command.
    fn describe(
        &self,
        text: &mut String,
        id: &SandboxId,
        exec: u64,
        progress: &Progress,
        again: bool,
        ends: Option<Instant>,
    ) -> bool {
        text.push_str(&format!("sandbox {id}, exec {exec}: "));
        let mut failed = false;
        match &progress.result {
            None => {
                let wait = self.wait.as_secs();
                text.push_str(&format!(
                    "still running after this call waited {wait}s. Call run again with \
                     sandbox \"{id}\" and exec_id {exec} to wait up to {wait}s more and get \
                     the output that follows, or call stop with sandbox \"{id}\" to end it \
                     now. Until it ends, the sandbox takes no other command."
                ));
                if let Some(ends) = ends {
                    text.push_str(&format!(" Its timeout ends it in {}.", left(ends)));
                }
                text.push('\n');
            }
            Some(result) => {
                let took = seconds(result.duration_ms);
                match result.status {
                    Status::Exited => {
                        text.push_str(&format!("exit code {}, ran for {took}\n", result.exit_code))
                    }
                    Status::Signaled => text.push_str(&format!(
                        "killed by signal {}, exit code {}, ran for {took}\n",
                        result.signal.unwrap_or(0),
                        result.exit_code
                    )),
                    // The VM is ended with the disk mounted, so the journal
                    // keeps the filesystem sound but not the latest writes.
                    Status::TimedOut => text.push_str(&format!(
                        "timed out after {took} and the sandbox was stopped, exit code {}. \
                         Its files are kept, except what the command wrote in its last \
                         seconds.\n",
                        result.exit_code
                    )),
                    // The guest's own doing, so a result and not a failure
                    // of the tool. The sentence is enclo's: nothing the
                    // guest wrote to its console is repeated here.
                    Status::SandboxStopped => text.push_str(
                        "the sandbox shut itself down or restarted before the command \
                         finished, so there is no exit code. Its files are kept, except what \
                         was written in its last seconds.\n",
                    ),
                    Status::Failed | Status::NotRun => {
                        failed = true;
                        text.push_str(&format!(
                            "enclo could not run the command to its end. {}\n",
                            result.error.as_deref().unwrap_or("It did not run.")
                        ));
                    }
                }
                for (name, cut, wrote) in [
                    ("stdout", result.stdout_truncated, result.stdout_bytes),
                    ("stderr", result.stderr_truncated, result.stderr_bytes),
                ] {
                    let limit = exec::DEFAULT_OUTPUT_LIMIT;
                    if cut && wrote > limit {
                        text.push_str(&format!(
                            "(Only the first {limit} bytes of {name} were kept. The command \
                             wrote {wrote}.)\n"
                        ));
                    } else if cut {
                        // Under the limit and still cut: the host could not
                        // store it, a full volume being the usual reason.
                        text.push_str(&format!(
                            "(Part of {name} is missing. The command wrote {wrote} bytes of \
                             it and the user's machine could not store them all.)\n"
                        ));
                    }
                }
            }
        }

        let when = match (again, progress.result.is_some()) {
            (true, _) => " since the last call",
            (false, false) => " so far",
            (false, true) => "",
        };
        let running = progress.result.is_none();
        section(text, "stdout", when, &progress.stdout, running);
        section(text, "stderr", when, &progress.stderr, running);
        if progress.stdout.is_empty() && progress.stderr.is_empty() {
            text.push_str(if again {
                "\n(no new output)\n"
            } else {
                "\n(no output)\n"
            });
        }
        failed
    }

    fn create(&self, args: &Args) -> Result<Reply> {
        args.allow(&["from", "cpus", "memory_mib", "network"])?;
        // The same limits the schema states. The store checks them again,
        // and the minimums with them.
        let limits = self.backend.limits();
        let cpus = args
            .number("cpus")?
            .map(|n| {
                u8::try_from(n)
                    .ok()
                    .filter(|&cpus| cpus <= limits.max_cpus)
                    .ok_or_else(|| {
                        anyhow!(
                            "`cpus` must be between 1 and {}, the number of cores of the \
                             user's machine, got {n}",
                            limits.max_cpus
                        )
                    })
            })
            .transpose()?;
        let memory_mib = args
            .number("memory_mib")?
            .map(|n| {
                u32::try_from(n)
                    .ok()
                    .filter(|&mib| mib <= limits.max_memory_mib)
                    .ok_or_else(|| {
                        anyhow!(
                            "`memory_mib` must be between {} and {}, half the memory of the \
                             user's machine, got {n}",
                            store::MIN_MEMORY_MIB,
                            limits.max_memory_mib
                        )
                    })
            })
            .transpose()?;
        let options = CreateOptions {
            cpus,
            memory_mib,
            network: args.flag("network")?,
            from: args
                .text("from")?
                .map(|text| self.named(text, "from"))
                .transpose()?,
            label: Some(LABEL.to_owned()),
            make_current: false,
        };
        let meta = self.backend.create(&options)?;
        let id = SandboxId::parse(&meta.id)?;

        let mut text = format!(
            "Created sandbox {id}: {}, {} MiB of memory, network {}",
            vcpus(meta.cpus),
            meta.memory_mib,
            if meta.network { "on" } else { "off" }
        );
        match &meta.forked_from {
            Some(from) => text.push_str(&format!(", a copy of the disk of {from}.")),
            None => text.push_str(", an empty disk."),
        }
        // The first sandbox a session makes is the one it means from then
        // on, whichever tool made it.
        let mut state = self.state();
        match &state.session {
            Some(session) => text.push_str(&format!(
                " Pass \"{id}\" as `sandbox` to use it. Calls that leave `sandbox` out still \
                 use {session}."
            )),
            None => {
                state.session = Some(id.clone());
                text.push_str(
                    " It is now this session's sandbox, used by calls that leave `sandbox` out.",
                );
            }
        }
        Ok(Reply::text(text))
    }

    /// Runs the commands of a file transfer to the end, or stops them when
    /// they take longer than one call may.
    fn transfer(&self, id: &SandboxId, request: &Request, what: &str) -> Result<Transferred> {
        let deadline = Instant::now() + self.wait;
        // The wait for a busy sandbox may take two thirds of the call's
        // time, which leaves the transfer itself far more than it needs.
        let (exec, unseen) = self.start(id, request, deadline - self.wait / 3)?;
        let max = request.output_limit_bytes as usize;
        let progress = self
            .backend
            .wait(id, exec, Offsets::default(), deadline, max)?;
        let Some(result) = progress.result else {
            let stopped = self.backend.stop(id);
            bail!(
                "{what} took longer than {}s in sandbox {id} and was {}",
                self.wait.as_secs(),
                match stopped {
                    Ok(_) => "stopped".to_owned(),
                    Err(err) => format!("left running, because stopping it failed: {err:#}"),
                }
            );
        };
        if result.stdout_truncated || progress.stdout.omitted > 0 {
            bail!("sandbox {id} answered with more output than {what} can produce");
        }
        // The window is as large as the transfer's own reply may be. An error
        // message is worth far less of a result than that.
        let said = progress.stderr.to_text();
        Ok(Transferred {
            result,
            stdout: progress.stdout.head,
            stderr: cap_middle(said.as_bytes(), ERROR_CAP).to_text(),
            unseen,
        })
    }

    fn write_file(&self, args: &Args) -> Result<Reply> {
        args.allow(&["path", "content", "sandbox"])?;
        let path = args.need_text("path")?;
        let content = args.need_text("content")?;
        let request = transfer::write_request(path, content.as_bytes())?;

        let (id, note) = self.target(args.text("sandbox")?)?;
        let done = self.transfer(&id, &request, "writing the file")?;
        let incomplete = "The file may be missing or incomplete";
        if !done.result.succeeded() {
            bail!(
                "{path} could not be written in sandbox {id}: {}. {incomplete}",
                done.why()
            );
        }
        let size = transfer::written_size(&done.stdout)?;
        if size != content.len() as u64 {
            bail!(
                "{path} in sandbox {id} is {size} bytes after writing {}. {incomplete}",
                content.len()
            );
        }
        let mut text = note.map(|note| note + "\n").unwrap_or_default();
        text.push_str(&format!("sandbox {id}: wrote {size} bytes to {path}"));
        if let Some(unseen) = &done.unseen {
            text.push_str(&format!("\n{unseen}"));
        }
        Ok(Reply::text(text))
    }

    fn read_file(&self, args: &Args) -> Result<Reply> {
        args.allow(&["path", "sandbox", "max_bytes"])?;
        let path = args.need_text("path")?;
        let max_bytes = args
            .number("max_bytes")?
            .unwrap_or(transfer::DEFAULT_READ_BYTES);
        let request = transfer::read_request(path, max_bytes)?;

        let (id, note) = self.target(args.text("sandbox")?)?;
        let done = self.transfer(&id, &request, "reading the file")?;
        if !done.result.succeeded() {
            let why = match done.result.status {
                Status::Exited => transfer::read_failure(done.result.exit_code, path, id.as_str()),
                _ => None,
            };
            bail!(why.unwrap_or_else(|| format!(
                "{path} could not be read in sandbox {id}: {}",
                done.why()
            )));
        }
        let mut file = transfer::parse_read(&done.stdout, max_bytes)?;
        let size = file.size.max(file.bytes.len() as u64);
        let partial = (file.bytes.len() as u64) < size;
        let mut halved = false;
        if partial {
            // The cut may have landed inside a character. That is not a
            // sign of a binary file, so the half character is dropped.
            let cut = incomplete_suffix(&file.bytes);
            file.bytes.truncate(file.bytes.len() - cut);
            halved = cut > 0;
        }

        let mut head = note.map(|note| note + "\n").unwrap_or_default();
        if let Some(unseen) = &done.unseen {
            head.push_str(&format!("{unseen}\n"));
        }
        head.push_str(&format!("sandbox {id}: {path} is "));
        let text = match String::from_utf8(file.bytes) {
            Ok(text) if !text.contains('\0') => text,
            _ => {
                head.push_str(&format!(
                    "a binary file of {size} bytes, so its content is not shown. Look inside \
                     with run and a tool such as xxd or strings."
                ));
                return Ok(Reply::text(head));
            }
        };
        if size == 0 {
            head.push_str("empty, 0 bytes.");
            return Ok(Reply::text(head));
        }
        if text.is_empty() {
            // Not an empty file: nothing of it fits in what was asked for.
            head.push_str(&format!("{size} bytes"));
            head.push_str(&if halved {
                format!(
                    ", and none of it is shown: `max_bytes` of {max_bytes} ends inside its \
                     first character. Ask for at least 4."
                )
            } else {
                ", and the sandbox returned none of them.".to_owned()
            });
            return Ok(Reply::text(head));
        }
        if partial {
            head.push_str(&format!(
                "{size} bytes of text. Its first {} bytes follow. Ask for more with \
                 `max_bytes`, up to {}, or read a part with run and head, tail or sed.",
                text.len(),
                transfer::MAX_READ_BYTES
            ));
        } else {
            head.push_str(&format!("{size} bytes of text, which follow."));
        }
        if text.trim().is_empty() {
            // A block of nothing but white space is refused by some
            // harnesses, so such a file is spelled out as a JSON string.
            head.push_str(&format!(" It is all white space: {}", Value::from(text)));
            return Ok(Reply::text(head));
        }
        // The file's text is a block of its own, exactly as it is on disk,
        // with nothing of enclo's before or after it.
        Ok(Reply {
            blocks: vec![head, text],
            is_error: false,
        })
    }

    fn list(&self, args: &Args) -> Result<Reply> {
        args.allow(&[])?;
        let all = self.backend.list()?;
        let session = self.state().session.clone();
        let mut text = match all.len() {
            0 => "There are no sandboxes.".to_owned(),
            1 => "1 sandbox:".to_owned(),
            n => format!("{n} sandboxes:"),
        };
        let mut session_listed = false;
        for info in &all {
            let mine = session
                .as_ref()
                .is_some_and(|id| id.as_str() == info.meta.id);
            session_listed |= mine;
            text.push_str(&format!(
                "\n{} {}  {}  created {}  last used {}  disk {}  {}  {} MiB  network {}",
                if mine { "*" } else { " " },
                info.meta.id,
                if info.running { "running" } else { "idle" },
                info.meta.created,
                info.last_used.as_deref().unwrap_or("never"),
                human_bytes(info.disk_bytes),
                vcpus(info.meta.cpus),
                info.meta.memory_mib,
                if info.meta.network { "on" } else { "off" },
            ));
            if let Some(from) = &info.meta.forked_from {
                text.push_str(&format!("  copied from {from}"));
            }
        }
        text.push_str(if session_listed {
            "\n`*` marks this session's sandbox, used by calls that leave `sandbox` out."
        } else {
            "\nThis session has no sandbox yet. One is created by the first call that leaves \
             `sandbox` out."
        });
        Ok(Reply::text(text))
    }

    fn remove(&self, args: &Args) -> Result<Reply> {
        args.allow(&["sandbox", "force"])?;
        // No falling back to the session's sandbox here, and no word that
        // stands for one: what is deleted is named in full.
        let id = self.named(args.need_text("sandbox")?, "remove")?;
        let force = args.flag("force")?.unwrap_or(false);
        self.backend.remove(&id, force).map_err(|err| {
            // The store's own message names a command line flag.
            if force || !format!("{err:#}").contains("--force") {
                return err;
            }
            anyhow!(
                "sandbox {id} is running a command. Wait for it to finish, or pass `force` \
                 as true to stop it and remove the sandbox"
            )
        })?;

        let mut state = self.state();
        state.execs.retain(|t| t.sandbox != id);
        let mut text = format!("Removed sandbox {id} and everything on its disk.");
        if state.session.as_ref() == Some(&id) {
            state.session = None;
            text.push_str(
                " It was this session's sandbox. The next call that leaves `sandbox` out \
                 creates a new, empty one.",
            );
        }
        Ok(Reply::text(text))
    }

    /// Ends the command running in a sandbox.
    fn stop(&self, args: &Args) -> Result<Reply> {
        args.allow(&["sandbox"])?;
        let id = match args.text("sandbox")? {
            Some(text) => self.named(text, "sandbox")?,
            None => self.state().session.clone().ok_or_else(|| {
                anyhow!(
                    "this session has no sandbox yet, so it has no command to stop. Pass \
                     `sandbox` to stop a command in another one"
                )
            })?,
        };
        // The command this server knows of there, if it is one of its own.
        // Looked up before the stop, not after it. A call that waits on
        // the same command sees it end as soon as the stop has killed it,
        // and marks it finished on its own thread. Looked up afterwards,
        // the command would by then pass for one that some other program
        // started, and the answer would not name it.
        let exec = self
            .state()
            .execs
            .iter()
            .rev()
            .find(|t| t.sandbox == id && !t.finished)
            .map(|tracked| tracked.exec);
        let stopped = self.backend.stop(&id)?;
        if let Some(exec) = exec {
            if let Some(tracked) = self.state().tracked(&id, exec) {
                // The model ended it, so it does not need telling that it
                // ended.
                tracked.unread = false;
            }
        }
        if !stopped {
            return Ok(Reply::text(format!(
                "sandbox {id} is not running a command, so nothing was stopped."
            )));
        }
        let mut text = format!("sandbox {id}: stopped ");
        match exec {
            Some(exec) => text.push_str(&format!(
                "exec {exec}. Call run with sandbox \"{id}\" and exec_id {exec} for the \
                 output it wrote before that."
            )),
            None => text.push_str("the command it was running."),
        }
        text.push_str(
            " The sandbox's files are kept, except what the command wrote in its last \
             seconds, and the sandbox takes commands again.",
        );
        Ok(Reply::text(text))
    }
}

/// How a file transfer ended.
struct Transferred {
    result: ExecResult,
    stdout: Vec<u8>,
    /// What the commands wrote to stderr, cut short.
    stderr: String,
    /// A line about an earlier command that ended unseen. See
    /// [`Tools::ended_unseen`].
    unseen: Option<String>,
}

impl Transferred {
    /// Why a transfer that did not succeed did not, as the end of a sentence.
    fn why(&self) -> String {
        let said = self.stderr.trim();
        let said = if said.is_empty() {
            String::new()
        } else {
            format!(", and the sandbox said: {said}")
        };
        match self.result.status {
            Status::Exited => format!("exit code {}{said}", self.result.exit_code),
            Status::Signaled => {
                format!("killed by signal {}{said}", self.result.signal.unwrap_or(0))
            }
            Status::TimedOut => format!("it timed out and the sandbox was stopped{said}"),
            Status::SandboxStopped => {
                format!("the sandbox shut itself down or restarted in the middle of it{said}")
            }
            Status::Failed | Status::NotRun => self
                .result
                .error
                .clone()
                .unwrap_or_else(|| "enclo could not run it".to_owned()),
        }
    }
}

/// The `sandbox` argument, which every tool that works in one describes the
/// same way.
fn sandbox_property() -> Value {
    json!({
        "type": "string",
        "description": "The id of the sandbox to use, such as sb_k3m9x2pq. Leave it out to \
                        use this session's sandbox, which is created on first use.",
    })
}

/// What `tools/list` answers: each tool's name, a description the model
/// reads to decide when to call it, and the JSON Schema of its arguments.
/// `limits` are the machine's, so the schema states the largest sandbox it
/// takes and a model has something to go by.
pub fn definitions(limits: Limits) -> Value {
    let wait = RUN_WAIT.as_secs();
    json!([
        {
            "name": "run",
            "title": "Run a command in a sandbox",
            "description": format!(
                "Run a shell command in a sandbox, an Alpine Linux microVM with internet \
                 access and no access to the user's machine. Returns the exit code, stdout \
                 and stderr. Files and installed packages persist between calls, processes \
                 do not. A command that takes longer than {wait} seconds comes back as \
                 still running with an exec_id: call run again with that exec_id to wait \
                 for more, or call stop to end it."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "A shell command line, run as `sh -c <command>` by \
                                        root. Required unless exec_id is given.",
                    },
                    "sandbox": sandbox_property(),
                    "cwd": {
                        "type": "string",
                        "description": "The directory to run in, absolute. It must exist. \
                                        Default /root.",
                    },
                    "timeout_seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TIMEOUT_SECS,
                        "default": exec::DEFAULT_TIMEOUT_SECS,
                        "description": "How long the command may run before it is stopped \
                                        with exit code 124.",
                    },
                    "exec_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": format!(
                            "The exec_id of a command an earlier call reported as still \
                             running. Send it with `sandbox` and nothing else to wait up to \
                             {wait} seconds more and get the output since the last call."
                        ),
                    },
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": false, "openWorldHint": true },
        },
        {
            "name": "create",
            "title": "Create a sandbox",
            "description": "Create another sandbox and return its id: an empty one, or a \
                            copy of an existing sandbox's disk with `from`. Not needed \
                            before run: this session's sandbox is created on first use.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": {
                        "type": "string",
                        "description": "The id of a sandbox to copy the disk of. It must \
                                        not be running a command.",
                    },
                    "cpus": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": limits.max_cpus,
                        "default": limits.default_cpus,
                        "description": "The number of vCPUs, at most the number of cores \
                                        of the user's machine.",
                    },
                    "memory_mib": {
                        "type": "integer",
                        "minimum": store::MIN_MEMORY_MIB,
                        "maximum": limits.max_memory_mib,
                        "default": limits.default_memory_mib,
                        "description": "Memory in MiB, at most half the memory of the \
                                        user's machine, which it is taken from.",
                    },
                    "network": {
                        "type": "boolean",
                        "default": true,
                        "description": "Whether the sandbox can reach the internet.",
                    },
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false },
        },
        {
            "name": "write_file",
            "title": "Write a file in a sandbox",
            "description": "Write text to a file in a sandbox, replacing what the file \
                            held and creating its parent directories. Takes up to 5 MiB.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "The file's absolute path in the sandbox, such as \
                                        /root/app/main.py.",
                    },
                    "content": {
                        "type": "string",
                        "description": "The text to write, exactly as the file should hold it.",
                    },
                    "sandbox": sandbox_property(),
                },
                "required": ["path", "content"],
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
        },
        {
            "name": "read_file",
            "title": "Read a file from a sandbox",
            "description": "Read a text file from a sandbox. Returns the text, or only \
                            the size when the file is binary.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "The file's absolute path in the sandbox.",
                    },
                    "sandbox": sandbox_property(),
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": transfer::MAX_READ_BYTES,
                        "default": transfer::DEFAULT_READ_BYTES,
                        "description": "The most to return, counted from the start of the file.",
                    },
                },
                "required": ["path"],
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "list",
            "title": "List sandboxes",
            "description": "List the sandboxes on this machine: id, whether a command is \
                            running, when it was created and last used, and disk space. \
                            This session's own is marked.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "remove",
            "title": "Remove a sandbox",
            "description": "Delete a sandbox and everything on its disk. This cannot be undone.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox": {
                        "type": "string",
                        "description": "The id of the sandbox to delete.",
                    },
                    "force": {
                        "type": "boolean",
                        "default": false,
                        "description": "Stop a command that is running there and remove \
                                        the sandbox anyway.",
                    },
                },
                "required": ["sandbox"],
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
        },
        {
            "name": "stop",
            "title": "Stop the command running in a sandbox",
            "description": "End the command that is running in a sandbox, without waiting \
                            for its timeout. The sandbox and its files are kept, except what \
                            the command wrote in its last seconds.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox": sandbox_property(),
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    const FIRST: &str = "sb_aaaaaaaa";
    const SECOND: &str = "sb_aaaaaaab";

    fn tools() -> Tools<Fake> {
        Tools::new(Fake::default(), Duration::ZERO)
    }

    fn call(tools: &Tools<Fake>, name: &str, arguments: Value) -> Reply {
        tools.call(name, arguments.as_object().unwrap()).unwrap()
    }

    /// A call that must succeed. Returns its first block.
    fn ok(tools: &Tools<Fake>, name: &str, arguments: Value) -> String {
        let reply = call(tools, name, arguments);
        assert!(!reply.is_error, "{name} failed: {:?}", reply.blocks);
        reply.blocks[0].clone()
    }

    /// A call that must fail. Returns the message.
    fn refused(tools: &Tools<Fake>, name: &str, arguments: Value) -> String {
        let reply = call(tools, name, arguments);
        assert!(reply.is_error, "{name} succeeded: {:?}", reply.blocks);
        assert_eq!(reply.blocks.len(), 1);
        reply.blocks[0].clone()
    }

    #[test]
    fn the_first_run_creates_the_sessions_sandbox_and_later_runs_reuse_it() {
        let tools = tools();
        let text = ok(&tools, "run", json!({ "command": "echo hi" }));
        assert_eq!(
            text,
            format!(
                "Created sandbox {FIRST} for this session.\n\
                 sandbox {FIRST}, exec 1: exit code 0, ran for 1.2s\n\
                 \nstdout:\nran: echo hi\n"
            )
        );
        let text = ok(&tools, "run", json!({ "command": "true" }));
        assert!(
            text.starts_with(&format!("sandbox {FIRST}, exec 2: exit code 0")),
            "{text}"
        );

        let inner = tools.backend.lock();
        assert_eq!(inner.sandboxes.len(), 1);
        assert_eq!(inner.sandboxes[0].label.as_deref(), Some("mcp"));
        let command = &inner.execs[0].request.commands[0];
        assert_eq!(command.argv, ["sh", "-c", "echo hi"]);
        assert_eq!((command.cwd.as_str(), command.timeout_secs), ("/root", 600));
        assert_eq!(command.env, ["HOME=/root"]);
    }

    #[test]
    fn run_passes_on_the_directory_and_the_timeout() {
        let tools = tools();
        ok(
            &tools,
            "run",
            json!({ "command": "make", "cwd": "/srv/app", "timeout_seconds": "90" }),
        );
        let inner = tools.backend.lock();
        let command = &inner.execs[0].request.commands[0];
        assert_eq!(
            (command.cwd.as_str(), command.timeout_secs),
            ("/srv/app", 90)
        );
    }

    #[test]
    fn a_failing_command_is_a_result_and_not_a_tool_error() {
        let tools = tools();
        tools
            .backend
            .plan(b"", b"sh: nope: not found\n", Some((Status::Exited, 127)));
        let text = ok(&tools, "run", json!({ "command": "nope" }));
        assert!(text.contains("exec 1: exit code 127"), "{text}");
        assert!(text.contains("\nstderr:\nsh: nope: not found\n"), "{text}");
        assert!(!text.contains("stdout"), "{text}");

        tools.backend.plan(b"", b"", Some((Status::Signaled, 137)));
        let text = ok(&tools, "run", json!({ "command": "kill -9 $$" }));
        assert!(text.contains("killed by signal 9, exit code 137"), "{text}");
        assert!(text.ends_with("\n(no output)\n"), "{text}");

        tools
            .backend
            .plan(b"partial\n", b"", Some((Status::TimedOut, 124)));
        let text = ok(
            &tools,
            "run",
            json!({ "command": "sleep 9", "timeout_seconds": 1 }),
        );
        assert!(text.contains("timed out after 1.2s"), "{text}");
        assert!(text.contains("exit code 124"), "{text}");
        assert!(text.contains("partial\n"), "{text}");
    }

    #[test]
    fn a_failure_of_enclo_itself_is_a_tool_error_that_still_names_the_sandbox() {
        let tools = tools();
        tools.backend.plan(b"", b"", Some((Status::Failed, 125)));
        let text = refused(&tools, "run", json!({ "command": "true" }));
        assert!(
            text.contains(&format!("sandbox {FIRST}, exec 1: enclo could not run")),
            "{text}"
        );
        assert!(text.contains("the fake backend failed it"), "{text}");
    }

    #[test]
    fn a_sandbox_that_stopped_itself_is_a_result_in_enclos_own_words() {
        let tools = tools();
        tools
            .backend
            .plan(b"going down\n", b"", Some((Status::SandboxStopped, 125)));
        let text = ok(&tools, "run", json!({ "command": "reboot" }));
        assert!(
            text.contains(&format!(
                "sandbox {FIRST}, exec 1: the sandbox shut itself down or restarted"
            )),
            "{text}"
        );
        assert!(text.contains("there is no exit code"), "{text}");
        // Not the install's fault, so nothing sends the reader to check it.
        assert!(
            !text.contains("doctor") && !text.contains("could not run"),
            "{text}"
        );
        assert!(text.contains("\nstdout:\ngoing down\n"), "{text}");
    }

    #[test]
    fn output_the_host_could_not_store_is_not_blamed_on_the_limit() {
        let tools = tools();
        tools
            .backend
            .plan(b"some\n", b"", Some((Status::Exited, 0)));
        ok(&tools, "run", json!({ "command": "true" }));
        {
            let mut inner = tools.backend.lock();
            let result = inner.execs[0].result.as_mut().unwrap();
            result.stdout_truncated = true;
            result.stdout_bytes = 969_968;
        }
        tools.state().execs.clear();
        let text = ok(&tools, "run", json!({ "sandbox": FIRST, "exec_id": 1 }));
        assert!(text.contains("Part of stdout is missing"), "{text}");
        assert!(text.contains("969968 bytes"), "{text}");
        assert!(!text.contains("Only the first"), "{text}");

        // Past the limit it is the limit that cut it.
        tools.backend.lock().execs[0]
            .result
            .as_mut()
            .unwrap()
            .stdout_bytes = 41_943_040;
        tools.state().execs.clear();
        let text = ok(&tools, "run", json!({ "sandbox": FIRST, "exec_id": 1 }));
        assert!(
            text.contains("Only the first 16777216 bytes of stdout were kept"),
            "{text}"
        );
    }

    #[test]
    fn a_long_command_is_collected_in_pieces_with_nothing_lost_or_repeated() {
        let tools = tools();
        tools.backend.plan(b"one\ntwo\n", b"warn 1\n", None);
        let first = ok(&tools, "run", json!({ "command": "long" }));
        assert!(
            first.contains("exec 1: still running after this call waited 0s"),
            "{first}"
        );
        assert!(
            first.contains(&format!("sandbox \"{FIRST}\" and exec_id 1")),
            "{first}"
        );
        assert!(first.contains("\nstdout so far:\none\ntwo\n"), "{first}");
        assert!(first.contains("\nstderr so far:\nwarn 1\n"), "{first}");

        // Nothing new yet.
        let idle = ok(&tools, "run", json!({ "exec_id": 1 }));
        assert!(idle.contains("still running"), "{idle}");
        assert!(idle.ends_with("\n(no new output)\n"), "{idle}");

        tools.backend.append(FIRST, 1, b"three\n");
        let second = ok(&tools, "run", json!({ "sandbox": FIRST, "exec_id": 1 }));
        assert!(
            second.contains("\nstdout since the last call:\nthree\n"),
            "{second}"
        );
        assert!(
            !second.contains("one") && !second.contains("warn"),
            "{second}"
        );

        tools.backend.append(FIRST, 1, b"four\n");
        tools.backend.finish(FIRST, 1, Status::Exited, 3);
        // A model may repeat the command next to the exec_id. It is not run again.
        let last = ok(&tools, "run", json!({ "command": "long", "exec_id": "1" }));
        assert!(last.contains("exec 1: exit code 3"), "{last}");
        assert!(
            last.contains("\nstdout since the last call:\nfour\n"),
            "{last}"
        );
        assert!(!last.contains("three"), "{last}");
        assert_eq!(tools.backend.lock().execs.len(), 1);

        // Asked once more after the end: the verdict again, and no output twice.
        let after = ok(&tools, "run", json!({ "exec_id": 1 }));
        assert!(after.contains("exit code 3"), "{after}");
        assert!(after.ends_with("\n(no new output)\n"), "{after}");
    }

    #[test]
    fn a_command_this_server_never_reported_on_is_shown_from_its_start() {
        // What a server started after the one that ran the command sees.
        let tools = tools();
        tools.backend.plan(b"one\ntwo\n", b"", None);
        ok(&tools, "run", json!({ "command": "long" }));
        tools.backend.finish(FIRST, 1, Status::Exited, 0);
        tools.state().execs.clear();

        let text = ok(&tools, "run", json!({ "sandbox": FIRST, "exec_id": 1 }));
        assert!(text.contains("exec 1: exit code 0"), "{text}");
        assert!(text.contains("\nstdout:\none\ntwo\n"), "{text}");
        assert!(!text.contains("since the last call"), "{text}");
    }

    #[test]
    fn a_character_cut_by_the_end_of_a_look_arrives_whole_in_the_next() {
        let tools = tools();
        let word = "caf\u{e9}\n".as_bytes();
        // The first look ends between the two bytes of the last letter.
        tools.backend.plan(&word[..4], b"", None);
        let first = ok(&tools, "run", json!({ "command": "long" }));
        assert!(first.contains("\nstdout so far:\ncaf\n"), "{first:?}");
        assert!(!first.contains('\u{fffd}'), "{first:?}");

        tools.backend.append(FIRST, 1, &word[4..]);
        tools.backend.finish(FIRST, 1, Status::Exited, 0);
        let second = ok(&tools, "run", json!({ "exec_id": 1 }));
        assert!(
            second.contains("\nstdout since the last call:\n\u{e9}\n"),
            "{second:?}"
        );
    }

    #[test]
    fn a_line_cut_by_the_end_of_a_look_is_said_to_be_unfinished() {
        let tools = tools();
        // One line, `A` then a crab then `B`, written in two parts with the
        // look in between landing inside the crab.
        let line = "A\u{1f980}B\n".as_bytes();
        tools.backend.plan(&line[..3], b"partial", None);
        let first = ok(&tools, "run", json!({ "command": "long" }));
        assert!(
            first.contains(
                "\nstdout so far:\nA\n(The last line of stdout is not finished: the next \
                 call's stdout goes on in the middle of that line.)\n"
            ),
            "{first:?}"
        );
        assert!(first.contains("\nstderr so far:\npartial\n(The last line of stderr"));

        tools.backend.append(FIRST, 1, &line[3..]);
        tools.backend.finish(FIRST, 1, Status::Exited, 0);
        let second = ok(&tools, "run", json!({ "exec_id": 1 }));
        assert!(
            second.contains("\nstdout since the last call:\n\u{1f980}B\n"),
            "{second:?}"
        );
        // The command is over, so nothing more follows and nothing says so.
        assert!(!second.contains("not finished"), "{second:?}");

        // A look that ends on a line break needs no note.
        tools.backend.plan(b"whole line\n", b"", None);
        let whole = ok(&tools, "run", json!({ "command": "long" }));
        assert!(!whole.contains("not finished"), "{whole:?}");
        // Nor does a finished command whose output has no line break at all.
        tools
            .backend
            .plan(b"no newline", b"", Some((Status::Exited, 0)));
        let done = ok(&tools, "run", json!({ "command": "printf" }));
        assert!(done.ends_with("\nstdout:\nno newline\n"), "{done:?}");
    }

    #[test]
    fn output_is_capped_keeping_the_start_and_the_end_and_saying_what_was_cut() {
        let tools = tools();
        let mut big = b"START\n".to_vec();
        big.extend(std::iter::repeat_n(b'x', 100_000));
        big.extend(b"\nEND\n");
        tools.backend.plan(&big, &big, Some((Status::Exited, 0)));
        let text = ok(&tools, "run", json!({ "command": "yes" }));
        assert!(text.contains("stdout:\nSTART\n"), "start missing");
        assert!(text.contains("\nEND\n"), "end missing");
        let cut = big.len() - OUTPUT_CAP;
        assert!(text.contains(&format!("[... {cut} bytes left out ...]")));
        assert!(text.contains(&format!(
            "({cut} bytes in the middle of stderr were left out"
        )));
        // Two streams of the cap each, plus the lines around them.
        assert!(
            text.chars().count() < 2 * OUTPUT_CAP + 1500,
            "{}",
            text.chars().count()
        );
    }

    #[test]
    fn a_cut_in_the_middle_of_a_character_leaves_no_broken_one() {
        // Three-byte characters between two single bytes, so that both cuts
        // land inside a character.
        let all = format!("x{}y", "\u{65e5}".repeat(20_001));
        let mut window = cap_middle(all.as_bytes(), OUTPUT_CAP);
        assert_ne!(incomplete_suffix(&window.head), 0);
        assert_eq!(window.tail[0] & 0xC0, 0x80);
        tidy(&mut window, false);
        assert_eq!(window.total(), all.len() as u64);
        let text = window.to_text();
        assert!(!text.contains('\u{fffd}'), "a broken character was shown");
        assert!(text.starts_with("x\u{65e5}") && text.ends_with("\u{65e5}y"));
    }

    #[test]
    fn bytes_that_are_not_text_are_replaced_and_not_refused() {
        let tools = tools();
        tools
            .backend
            .plan(b"ok \xff\xfe end\n", b"", Some((Status::Exited, 0)));
        let text = ok(&tools, "run", json!({ "command": "cat /bin/sh" }));
        assert!(text.contains("ok \u{fffd}\u{fffd} end\n"), "{text:?}");
    }

    #[test]
    fn incomplete_characters_are_measured() {
        assert_eq!(incomplete_suffix(b""), 0);
        assert_eq!(incomplete_suffix(b"abc"), 0);
        let crab = "\u{1f980}".as_bytes();
        for cut in 1..crab.len() {
            assert_eq!(incomplete_suffix(&crab[..cut]), cut, "cut at {cut}");
        }
        assert_eq!(incomplete_suffix(crab), 0);
        assert_eq!(incomplete_suffix("x\u{e9}".as_bytes()), 0);
        assert_eq!(incomplete_suffix(&"x\u{e9}".as_bytes()[..2]), 1);
        // Never part of a character, so not waited for.
        assert_eq!(incomplete_suffix(b"\xff"), 0);
        assert_eq!(incomplete_suffix(b"\x80\x80\x80"), 0);
    }

    #[test]
    fn a_busy_sandbox_says_which_command_to_wait_for() {
        let tools = tools();
        tools.backend.plan(b"", b"", None);
        ok(&tools, "run", json!({ "command": "long" }));
        tools.backend.lock().busy.push(FIRST.to_owned());
        let text = refused(&tools, "run", json!({ "command": "second" }));
        assert!(
            text.contains(&format!("sandbox {FIRST} is still running exec 1")),
            "{text}"
        );
        assert!(text.contains("exec_id 1"), "{text}");
        // The way out, and how long until the timeout takes it anyway.
        assert!(
            text.contains(&format!("call stop with sandbox \"{FIRST}\" to end it now")),
            "{text}"
        );
        assert!(text.contains("Its timeout ends it in about 9m"), "{text}");
        let text = refused(
            &tools,
            "write_file",
            json!({ "path": "/a", "content": "b" }),
        );
        assert!(text.contains("still running exec 1"), "{text}");

        // A command some other program started there is not known by number.
        let other = ok(&tools, "create", json!({}));
        assert!(other.contains(SECOND), "{other}");
        tools.backend.lock().busy.push(SECOND.to_owned());
        let text = refused(&tools, "run", json!({ "command": "x", "sandbox": SECOND }));
        assert!(
            text.contains(&format!("sandbox {SECOND} is running another command")),
            "{text}"
        );
        assert!(text.contains("Try again when it has finished"), "{text}");
    }

    #[test]
    fn a_call_waits_its_turn_for_a_sandbox_that_is_busy_for_a_moment() {
        let tools = std::sync::Arc::new(Tools::new(Fake::default(), Duration::from_secs(20)));
        ok(
            &tools,
            "write_file",
            json!({ "path": "/a", "content": "first" }),
        );
        // Another call holds the sandbox, as a read sent side by side would.
        tools.backend.lock().busy.push(FIRST.to_owned());
        let freeing = {
            let tools = std::sync::Arc::clone(&tools);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(150));
                tools.backend.lock().busy.clear();
            })
        };
        let started = Instant::now();
        let reply = call(&tools, "read_file", json!({ "path": "/a" }));
        assert!(!reply.is_error, "{:?}", reply.blocks);
        assert_eq!(reply.blocks[1], "first");
        assert!(started.elapsed() >= Duration::from_millis(150));
        freeing.join().unwrap();
    }

    #[test]
    fn a_call_does_not_wait_for_a_command_the_model_knows_is_running() {
        let tools = Tools::new(Fake::default(), Duration::from_secs(20));
        tools.backend.plan(b"", b"", None);
        // The fake does not wait, so this comes back as still running.
        let text = ok(&tools, "run", json!({ "command": "long" }));
        assert!(text.contains("still running"), "{text}");
        tools.backend.lock().busy.push(FIRST.to_owned());

        let started = Instant::now();
        let text = refused(&tools, "run", json!({ "command": "second" }));
        assert!(text.contains("exec_id 1"), "{text}");
        let text = refused(&tools, "read_file", json!({ "path": "/a" }));
        assert!(text.contains("still running exec 1"), "{text}");
        assert!(started.elapsed() < Duration::from_secs(5), "it waited");
    }

    #[test]
    fn a_command_that_ended_unasked_does_not_stand_in_the_way() {
        let tools = Tools::new(Fake::default(), Duration::from_millis(400));
        tools.backend.plan(b"unseen\n", b"", None);
        let text = ok(&tools, "run", json!({ "command": "long" }));
        assert!(text.contains("still running"), "{text}");
        // It ends, and the model never asks about it again. Later the
        // sandbox is busy with something else.
        tools.backend.append(FIRST, 1, b"more\n");
        tools.backend.finish(FIRST, 1, Status::Exited, 0);
        tools.backend.lock().busy.push(FIRST.to_owned());
        let text = refused(&tools, "run", json!({ "command": "second" }));
        assert!(text.contains("is running another command"), "{text}");
        assert!(!text.contains("exec_id"), "{text}");

        // What it printed after the first look is still there to collect.
        let text = ok(&tools, "run", json!({ "exec_id": 1 }));
        assert!(text.contains("exit code 0"), "{text}");
        assert!(
            text.contains("\nstdout since the last call:\nmore\n"),
            "{text}"
        );
        assert!(!text.contains("unseen"), "{text}");
    }

    #[test]
    fn a_command_that_ended_unseen_is_pointed_out_by_the_next_call_once() {
        let tools = tools();
        tools.backend.plan(b"", b"", None);
        let text = ok(&tools, "run", json!({ "command": "sleep 46; echo unread" }));
        assert!(text.contains("exec 1: still running"), "{text}");
        // It ends, nobody asks, and the model moves on to other commands.
        tools.backend.append(FIRST, 1, b"unread\n");
        tools.backend.finish(FIRST, 1, Status::Exited, 7);

        let next = ok(&tools, "run", json!({ "command": "true" }));
        let pointer = format!(
            "Exec 1 of sandbox {FIRST}, last reported as still running, has finished. Call \
             run with sandbox \"{FIRST}\" and exec_id 1"
        );
        assert!(next.starts_with(&pointer), "{next}");
        assert!(next.contains("its last 20 commands"), "{next}");
        assert!(
            next.contains(&format!("sandbox {FIRST}, exec 2: exit code 0")),
            "{next}"
        );
        // Said once, by whichever tool comes first.
        let after = ok(&tools, "run", json!({ "command": "true" }));
        assert!(!after.contains("has finished"), "{after}");
        // And the result is there to collect.
        let unread = ok(&tools, "run", json!({ "exec_id": 1 }));
        assert!(
            unread.contains("exit code 7") && unread.contains("unread\n"),
            "{unread}"
        );

        // The file tools say it too.
        tools.backend.plan(b"", b"", None);
        ok(&tools, "run", json!({ "command": "long" }));
        tools.backend.finish(FIRST, 4, Status::Exited, 0);
        let wrote = ok(
            &tools,
            "write_file",
            json!({ "path": "/a", "content": "x" }),
        );
        assert!(
            wrote.contains("Exec 4 of sandbox") && wrote.contains("exec_id 4"),
            "{wrote}"
        );
        tools.backend.plan(b"", b"", None);
        ok(&tools, "run", json!({ "command": "long" }));
        tools.backend.finish(FIRST, 6, Status::Exited, 0);
        let reply = call(&tools, "read_file", json!({ "path": "/a" }));
        assert!(reply.blocks[0].contains("exec_id 6"), "{:?}", reply.blocks);
        assert_eq!(reply.blocks[1], "x");

        // A command whose end the model has seen is never pointed at.
        tools.backend.plan(b"", b"", None);
        ok(&tools, "run", json!({ "command": "long" }));
        tools.backend.finish(FIRST, 8, Status::Exited, 0);
        ok(&tools, "run", json!({ "exec_id": 8 }));
        let quiet = ok(&tools, "run", json!({ "command": "true" }));
        assert!(!quiet.contains("has finished"), "{quiet}");
    }

    #[test]
    fn stop_ends_a_running_command_and_says_what_is_left_of_it() {
        let tools = tools();
        let text = refused(&tools, "stop", json!({}));
        assert!(text.contains("this session has no sandbox yet"), "{text}");

        tools.backend.plan(b"begun\n", b"", None);
        let text = ok(
            &tools,
            "run",
            json!({ "command": "sleep 500 & echo begun" }),
        );
        // The call that reports a command as running names the way out.
        assert!(
            text.contains(&format!("call stop with sandbox \"{FIRST}\" to end it now")),
            "{text}"
        );
        assert!(text.contains("Its timeout ends it in about 9m"), "{text}");
        assert!(text.contains("takes no other command"), "{text}");

        tools.backend.lock().busy.push(FIRST.to_owned());
        let text = ok(&tools, "stop", json!({}));
        assert_eq!(tools.backend.lock().stopped, [FIRST]);
        assert!(
            text.starts_with(&format!("sandbox {FIRST}: stopped exec 1.")),
            "{text}"
        );
        assert!(
            text.contains("exec_id 1") && text.contains("takes commands again"),
            "{text}"
        );
        // The sandbox is free, and the next command is not told that the
        // one the model itself stopped has finished.
        let next = ok(&tools, "run", json!({ "command": "true" }));
        assert!(
            next.starts_with(&format!("sandbox {FIRST}, exec 2")),
            "{next}"
        );

        // Nothing running: said, and not an error.
        let text = ok(&tools, "stop", json!({ "sandbox": FIRST }));
        assert!(text.contains("is not running a command"), "{text}");
        // A command some other program started there has no number here.
        tools.backend.lock().busy.push(FIRST.to_owned());
        let text = ok(&tools, "stop", json!({ "sandbox": FIRST }));
        assert!(
            text.contains("stopped the command it was running"),
            "{text}"
        );

        // A call that waits on the command sees it end while the stop is
        // still on its way back, and marks it finished first. The answer
        // names the command all the same.
        let tools = std::sync::Arc::new(self::tools());
        tools.backend.plan(b"begun\n", b"", None);
        ok(&tools, "run", json!({ "command": "echo begun; sleep 500" }));
        tools.backend.lock().busy.push(FIRST.to_owned());
        let waiting = std::sync::Arc::clone(&tools);
        *tools.backend.on_stop.lock().unwrap() = Some(Box::new(move || {
            let id = SandboxId::parse(FIRST).unwrap();
            waiting.state().tracked(&id, 1).unwrap().finished = true;
        }));
        let text = ok(&tools, "stop", json!({}));
        assert!(
            text.starts_with(&format!("sandbox {FIRST}: stopped exec 1.")),
            "{text}"
        );

        for (arguments, why) in [
            (json!({ "sandbox": "sb_zzzzzzzz" }), "does not exist"),
            (json!({ "sandbox": "current" }), "`current` does not name"),
            (json!({ "exec_id": 1 }), "no argument `exec_id`"),
        ] {
            let text = refused(&tools, "stop", arguments);
            assert!(text.contains(why), "{text}");
        }
    }

    #[test]
    fn the_word_current_never_reaches_a_sandbox_the_session_did_not_name() {
        let tools = tools();
        // The user's own sandbox, made at their terminal, and the session's.
        ok(&tools, "create", json!({}));
        ok(&tools, "create", json!({}));
        tools.state().session = Some(SandboxId::parse(SECOND).unwrap());
        tools.backend.lock().current = Some(FIRST.to_owned());

        for (tool, arguments) in [
            (
                "run",
                json!({ "sandbox": "current", "command": "cat /root/precious.txt" }),
            ),
            ("run", json!({ "sandbox": "current", "exec_id": 1 })),
            (
                "read_file",
                json!({ "sandbox": "current", "path": "/root/precious.txt" }),
            ),
            (
                "write_file",
                json!({ "sandbox": "current", "path": "/a", "content": "x" }),
            ),
            ("create", json!({ "from": "current" })),
            ("remove", json!({ "sandbox": "current" })),
            ("remove", json!({ "sandbox": "current", "force": true })),
            ("stop", json!({ "sandbox": "current" })),
        ] {
            let text = refused(&tools, tool, arguments.clone());
            assert!(
                text.contains("`current` does not name a sandbox here"),
                "{tool}: {text}"
            );
            assert!(text.contains("the list tool"), "{tool}: {text}");
        }
        let inner = tools.backend.lock();
        assert_eq!(inner.sandboxes.len(), 2, "one was removed or created");
        assert!(inner.execs.is_empty() && inner.stopped.is_empty());
    }

    #[test]
    fn what_a_model_is_told_about_a_bad_id_names_tools_and_not_the_command_line() {
        let tools = tools();
        for (tool, arguments) in [
            ("run", json!({ "sandbox": "", "command": "true" })),
            ("run", json!({ "sandbox": "my-sandbox", "command": "true" })),
            (
                "run",
                json!({ "sandbox": "sb_zzzzzzzz", "command": "true" }),
            ),
            ("create", json!({ "from": "nope" })),
            ("remove", json!({ "sandbox": "sb_zzzzzzzz" })),
            ("remove", json!({ "sandbox": "everything" })),
        ] {
            let text = refused(&tools, tool, arguments);
            assert!(text.contains("list tool"), "{tool}: {text}");
            for word in ["current", "enclo new", "enclo ls", "`enclo"] {
                assert!(!text.contains(word), "{tool} says {word:?}: {text}");
            }
        }
        // Only where there is a session sandbox to fall back on is leaving
        // the argument out offered.
        let text = refused(&tools, "run", json!({ "sandbox": "", "command": "true" }));
        assert!(text.contains("leave `sandbox` out"), "{text}");
        let text = refused(&tools, "remove", json!({ "sandbox": "" }));
        assert!(!text.contains("leave"), "{text}");
    }

    #[test]
    fn a_call_gives_up_on_a_busy_sandbox_when_its_time_is_up() {
        let tools = Tools::new(Fake::default(), Duration::from_millis(1200));
        ok(&tools, "create", json!({}));
        tools.backend.lock().busy.push(FIRST.to_owned());
        let started = Instant::now();
        let text = refused(&tools, "run", json!({ "command": "x" }));
        assert!(text.contains("is running another command"), "{text}");
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(1100), "{waited:?}");
        assert!(waited < Duration::from_secs(10), "{waited:?}");
        // A transfer keeps a third of its time for itself.
        let started = Instant::now();
        refused(
            &tools,
            "write_file",
            json!({ "path": "/a", "content": "x" }),
        );
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(700), "{waited:?}");
        assert!(waited < Duration::from_millis(1100), "{waited:?}");

        // While a call is waiting on the command that holds the sandbox,
        // the one that gave up says to try again, not to wait by number.
        tools.backend.lock().busy.clear();
        tools.backend.plan(b"", b"", None);
        ok(&tools, "run", json!({ "command": "long" }));
        tools.state().execs[0].waiting = true;
        tools.backend.lock().busy.push(FIRST.to_owned());
        let text = refused(&tools, "run", json!({ "command": "x" }));
        assert!(
            text.contains("Try again when the call that waits for it has returned"),
            "{text}"
        );
    }

    #[test]
    fn two_calls_cannot_wait_on_one_command_at_once() {
        let tools = tools();
        tools.backend.plan(b"", b"", None);
        ok(&tools, "run", json!({ "command": "long" }));
        tools.state().execs[0].waiting = true;
        let text = refused(&tools, "run", json!({ "exec_id": 1 }));
        assert!(
            text.contains("another call is already waiting for exec 1"),
            "{text}"
        );
    }

    #[test]
    fn bad_arguments_to_run_are_refused_before_anything_is_created() {
        let tools = tools();
        for (arguments, why) in [
            (json!({}), "`command` is required"),
            (json!({ "command": null }), "`command` is required"),
            (json!({ "command": 7 }), "`command` must be a string"),
            (json!({ "command": "  " }), "`command` is empty"),
            (
                json!({ "command": "x", "timeout": 5 }),
                "no argument `timeout`",
            ),
            (
                json!({ "command": "x", "timeout_seconds": 0 }),
                "between 1 and 3600",
            ),
            (
                json!({ "command": "x", "timeout_seconds": 3601 }),
                "between 1 and 3600",
            ),
            (
                json!({ "command": "x", "timeout_seconds": -5 }),
                "whole number",
            ),
            (
                json!({ "command": "x", "timeout_seconds": 1.5 }),
                "whole number",
            ),
            (
                json!({ "command": "x", "timeout_seconds": "soon" }),
                "whole number",
            ),
            (
                json!({ "command": "x", "cwd": "src" }),
                "`cwd` must be an absolute path",
            ),
            (
                json!({ "command": "x", "cwd": ["/"] }),
                "`cwd` must be a string",
            ),
            (json!({ "command": "x\u{0}y" }), "NUL"),
            (
                json!({ "command": "x", "sandbox": "../etc" }),
                "is not a sandbox id",
            ),
            (
                json!({ "command": "x", "sandbox": "sb_zzzzzzzz" }),
                "does not exist",
            ),
            (json!({ "exec_id": 0 }), "`exec_id` must be the number"),
            (json!({ "exec_id": 1 }), "this session has no sandbox yet"),
            (json!({ "exec_id": "one" }), "whole number"),
        ] {
            let text = refused(&tools, "run", arguments.clone());
            assert!(text.starts_with("run failed: "), "{text}");
            assert!(text.contains(why), "{arguments}: {text}");
        }
        let inner = tools.backend.lock();
        assert!(inner.sandboxes.is_empty() && inner.execs.is_empty());
    }

    #[test]
    fn an_exec_that_is_not_there_is_an_error_and_is_not_remembered() {
        let tools = tools();
        ok(&tools, "run", json!({ "command": "true" }));
        let text = refused(&tools, "run", json!({ "exec_id": 9 }));
        assert!(text.contains("has no exec 9"), "{text}");
        assert_eq!(tools.state().execs.len(), 1);
    }

    #[test]
    fn a_missing_install_is_reported_by_the_call_that_needs_it() {
        let tools = tools();
        tools.backend.lock().not_installed = true;
        let text = refused(&tools, "run", json!({ "command": "true" }));
        assert!(text.contains("make install"), "{text}");
        assert!(tools.state().session.is_none());
    }

    #[test]
    fn create_returns_the_id_and_the_first_sandbox_becomes_the_sessions() {
        let tools = tools();
        let text = ok(
            &tools,
            "create",
            json!({ "cpus": 4, "memory_mib": 512, "network": false }),
        );
        assert!(
            text.starts_with(&format!("Created sandbox {FIRST}: 4 vCPUs, 512 MiB")),
            "{text}"
        );
        assert!(
            text.contains("network off") && text.contains("an empty disk"),
            "{text}"
        );
        assert!(text.contains("now this session's sandbox"), "{text}");
        // So a run that names no sandbox goes there, and makes no other.
        let run = ok(&tools, "run", json!({ "command": "true" }));
        assert!(
            run.starts_with(&format!("sandbox {FIRST}, exec 1")),
            "{run}"
        );

        let text = ok(&tools, "create", json!({ "from": FIRST }));
        assert!(
            text.contains(&format!("Created sandbox {SECOND}")),
            "{text}"
        );
        assert!(
            text.contains(&format!("a copy of the disk of {FIRST}")),
            "{text}"
        );
        assert!(text.contains(&format!("still use {FIRST}")), "{text}");
        assert_eq!(tools.state().session.as_ref().unwrap().as_str(), FIRST);
    }

    #[test]
    fn bad_arguments_to_create_are_refused() {
        let tools = tools();
        for (arguments, why) in [
            (json!({ "cpus": 0 }), "at least 1 vCPU"),
            // The stand-in machine has 8 cores and 16 GiB.
            (json!({ "cpus": 9 }), "`cpus` must be between 1 and 8"),
            (json!({ "cpus": 64 }), "`cpus` must be between 1 and 8"),
            (json!({ "cpus": 256 }), "`cpus` must be between 1 and 8"),
            (json!({ "cpus": "two" }), "whole number"),
            (json!({ "memory_mib": 64 }), "128 MiB"),
            (
                json!({ "memory_mib": 8193 }),
                "`memory_mib` must be between 128 and 8192",
            ),
            (
                json!({ "memory_mib": 99999999 }),
                "`memory_mib` must be between 128 and 8192",
            ),
            (
                json!({ "memory_mib": 99999999999u64 }),
                "`memory_mib` must be between 128 and 8192",
            ),
            (
                json!({ "network": "yes" }),
                "`network` must be true or false",
            ),
            (json!({ "from": "sb_zzzzzzzz" }), "does not exist"),
            (json!({ "from": 3 }), "`from` must be a string"),
            (json!({ "name": "x" }), "no argument `name`"),
        ] {
            let text = refused(&tools, "create", arguments.clone());
            assert!(text.contains(why), "{arguments}: {text}");
        }
        assert!(tools.backend.lock().sandboxes.is_empty());
        // The largest the machine takes is accepted.
        let text = ok(&tools, "create", json!({ "cpus": 8, "memory_mib": 8192 }));
        assert!(text.contains("8 vCPUs, 8192 MiB"), "{text}");
    }

    #[test]
    fn a_file_written_is_read_back_exactly() {
        let tools = tools();
        let content = "say \"hi\" and 'bye'\n$HOME `id` $(reboot) \\n \\\\\n\
                       caf\u{e9} \u{65e5}\u{672c}\u{8a9e} \u{1f980}\r\n\ttab\n";
        let path = "/root/dir with space/it's $(x).txt";
        let text = ok(
            &tools,
            "write_file",
            json!({ "path": path, "content": content }),
        );
        assert_eq!(
            text,
            format!(
                "Created sandbox {FIRST} for this session.\n\
                 sandbox {FIRST}: wrote {} bytes to {path}",
                content.len()
            )
        );

        let reply = call(&tools, "read_file", json!({ "path": path }));
        assert!(!reply.is_error);
        assert_eq!(
            reply.blocks,
            [
                format!(
                    "sandbox {FIRST}: {path} is {} bytes of text, which follow.",
                    content.len()
                ),
                content.to_owned()
            ]
        );
    }

    #[test]
    fn a_megabyte_survives_the_trip_through_chunks() {
        let tools = tools();
        let line = "0123456789 \u{e9}\u{65e5} \"quoted\" $dollar \\back\n";
        let content: String = line.repeat(1024 * 1024 / line.len() + 1);
        assert!(content.len() > 1024 * 1024);
        ok(
            &tools,
            "write_file",
            json!({ "path": "/big.txt", "content": content }),
        );
        {
            let inner = tools.backend.lock();
            // One boot: empty the file, two commands of chunks, the size.
            assert_eq!(inner.execs.len(), 1);
            assert_eq!(inner.execs[0].request.commands.len(), 4);
            assert_eq!(inner.files[FIRST]["/big.txt"], content.as_bytes());
        }
        let reply = call(
            &tools,
            "read_file",
            json!({ "path": "/big.txt", "max_bytes": 2 * 1024 * 1024 }),
        );
        assert!(!reply.is_error, "{:?}", reply.blocks[0]);
        assert!(reply.blocks[1] == content, "the megabyte came back changed");
    }

    #[test]
    fn a_long_file_is_cut_at_a_character_and_says_how_much_there_is() {
        let tools = tools();
        let content = "\u{65e5}".repeat(100);
        ok(
            &tools,
            "write_file",
            json!({ "path": "/j.txt", "content": content }),
        );
        // 100 bytes is 33 characters and one byte of the next.
        let reply = call(
            &tools,
            "read_file",
            json!({ "path": "/j.txt", "max_bytes": 100 }),
        );
        assert!(!reply.is_error);
        assert_eq!(reply.blocks[1], "\u{65e5}".repeat(33));
        assert!(reply.blocks[0].contains("is 300 bytes of text. Its first 99 bytes follow"));
        assert!(reply.blocks[0].contains("max_bytes"), "{}", reply.blocks[0]);
    }

    #[test]
    fn a_file_is_not_called_empty_because_max_bytes_cut_its_first_character() {
        let tools = tools();
        // Three characters of two bytes each.
        ok(
            &tools,
            "write_file",
            json!({ "path": "/e3", "content": "\u{e9}\u{e9}\u{e9}" }),
        );
        let reply = call(
            &tools,
            "read_file",
            json!({ "path": "/e3", "max_bytes": 1 }),
        );
        assert!(!reply.is_error);
        assert_eq!(reply.blocks.len(), 1);
        let text = &reply.blocks[0];
        assert!(!text.contains("empty"), "{text}");
        assert!(text.contains("/e3 is 6 bytes"), "{text}");
        assert!(
            text.contains("`max_bytes` of 1 ends inside its first character"),
            "{text}"
        );
        // One byte more and the first character fits.
        let reply = call(
            &tools,
            "read_file",
            json!({ "path": "/e3", "max_bytes": 2 }),
        );
        assert_eq!(reply.blocks[1], "\u{e9}");
        assert!(reply.blocks[0].contains("Its first 2 bytes follow"));
    }

    #[test]
    fn empty_blank_and_binary_files_are_described_and_not_shown() {
        let tools = tools();
        ok(
            &tools,
            "write_file",
            json!({ "path": "/empty", "content": "" }),
        );
        let reply = call(&tools, "read_file", json!({ "path": "/empty" }));
        assert_eq!(
            reply.blocks,
            [format!("sandbox {FIRST}: /empty is empty, 0 bytes.")]
        );

        ok(
            &tools,
            "write_file",
            json!({ "path": "/blank", "content": " \n\t\n" }),
        );
        let reply = call(&tools, "read_file", json!({ "path": "/blank" }));
        assert_eq!(reply.blocks.len(), 1);
        assert!(reply.blocks[0].ends_with(r#"It is all white space: " \n\t\n""#));

        // A file with a NUL, which only another tool could have written.
        ok(
            &tools,
            "write_file",
            json!({ "path": "/bin1", "content": "a\u{0}b" }),
        );
        let reply = call(&tools, "read_file", json!({ "path": "/bin1" }));
        assert!(!reply.is_error);
        assert_eq!(reply.blocks.len(), 1);
        assert!(
            reply.blocks[0].contains("/bin1 is a binary file of 3 bytes"),
            "{:?}",
            reply
        );

        tools
            .backend
            .lock()
            .files
            .get_mut(FIRST)
            .unwrap()
            .insert("/bin2".into(), vec![0xff; 9]);
        let reply = call(&tools, "read_file", json!({ "path": "/bin2" }));
        assert!(
            reply.blocks[0].contains("/bin2 is a binary file of 9 bytes"),
            "{:?}",
            reply
        );
    }

    #[test]
    fn file_tools_refuse_what_they_cannot_do() {
        let tools = tools();
        let big = "x".repeat(transfer::MAX_WRITE_BYTES + 1);
        for (name, arguments, why) in [
            (
                "write_file",
                json!({ "content": "x" }),
                "`path` is required",
            ),
            (
                "write_file",
                json!({ "path": "/a" }),
                "`content` is required",
            ),
            (
                "write_file",
                json!({ "path": "a", "content": "x" }),
                "must be absolute",
            ),
            (
                "write_file",
                json!({ "path": "/a/", "content": "x" }),
                "ends with a slash",
            ),
            (
                "write_file",
                json!({ "path": "/a", "content": 5 }),
                "`content` must be a string",
            ),
            (
                "write_file",
                json!({ "path": "/a", "content": big }),
                "at most 5242880",
            ),
            (
                "write_file",
                json!({ "path": "/a", "content": "x", "mode": "755" }),
                "no argument",
            ),
            ("read_file", json!({}), "`path` is required"),
            (
                "read_file",
                json!({ "path": "etc/passwd" }),
                "must be absolute",
            ),
            (
                "read_file",
                json!({ "path": "/a", "max_bytes": 0 }),
                "between 1 and 5242880",
            ),
            (
                "read_file",
                json!({ "path": "/a", "max_bytes": 5242881 }),
                "between 1 and 5242880",
            ),
            (
                "read_file",
                json!({ "path": "/a", "max_bytes": "lots" }),
                "whole number",
            ),
        ] {
            let text = refused(&tools, name, arguments);
            assert!(text.contains(why), "{name}: {text}");
        }
        // None of them got as far as making a sandbox.
        assert!(tools.backend.lock().sandboxes.is_empty());

        let text = refused(&tools, "read_file", json!({ "path": "/nope" }));
        assert_eq!(
            text,
            format!("read_file failed: /nope does not exist in sandbox {FIRST}")
        );
    }

    #[test]
    fn a_transfer_that_outlasts_the_call_is_stopped() {
        let tools = tools();
        tools.backend.lock().hang_transfers = true;
        let text = refused(
            &tools,
            "write_file",
            json!({ "path": "/a", "content": "x" }),
        );
        assert!(text.contains("took longer than 0s"), "{text}");
        assert!(
            text.contains(&format!("sandbox {FIRST} and was stopped")),
            "{text}"
        );
        assert_eq!(tools.backend.lock().stopped, [FIRST]);
    }

    #[test]
    fn the_list_marks_the_sessions_sandbox() {
        let tools = tools();
        let text = ok(&tools, "list", json!({}));
        assert!(text.starts_with("There are no sandboxes."), "{text}");
        assert!(text.contains("This session has no sandbox yet"), "{text}");

        ok(&tools, "run", json!({ "command": "true" }));
        ok(&tools, "create", json!({ "from": FIRST, "network": false }));
        tools.backend.lock().busy.push(SECOND.to_owned());
        let text = ok(&tools, "list", json!({}));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "2 sandboxes:");
        assert!(
            lines[1].starts_with(&format!("* {FIRST}  idle  created 2026-")),
            "{text}"
        );
        assert!(
            lines[1].contains("disk 4.5M  2 vCPUs  2048 MiB  network on"),
            "{text}"
        );
        assert!(
            lines[2].starts_with(&format!("  {SECOND}  running  ")),
            "{text}"
        );
        assert!(
            lines[2].ends_with(&format!("network off  copied from {FIRST}")),
            "{text}"
        );
        assert!(
            lines[3].contains("`*` marks this session's sandbox"),
            "{text}"
        );

        assert!(refused(&tools, "list", json!({ "all": true })).contains("no argument `all`"));
    }

    #[test]
    fn remove_deletes_and_the_session_gets_a_new_sandbox_when_it_needs_one() {
        let tools = tools();
        ok(&tools, "run", json!({ "command": "true" }));
        assert!(refused(&tools, "remove", json!({})).contains("`sandbox` is required"));
        assert!(refused(&tools, "remove", json!({ "sandbox": "sb_zzzzzzzz" })).contains("exist"));

        tools.backend.lock().busy.push(FIRST.to_owned());
        let text = refused(&tools, "remove", json!({ "sandbox": FIRST }));
        assert!(text.contains("pass `force` as true"), "{text}");
        assert!(!text.contains("--force"), "{text}");

        let text = ok(&tools, "remove", json!({ "sandbox": FIRST, "force": true }));
        assert!(
            text.starts_with(&format!("Removed sandbox {FIRST}")),
            "{text}"
        );
        assert!(text.contains("It was this session's sandbox"), "{text}");
        assert!(tools.state().execs.is_empty());

        let text = ok(&tools, "run", json!({ "command": "true" }));
        assert!(
            text.starts_with(&format!("Created sandbox {SECOND} for this session.")),
            "{text}"
        );
    }

    #[test]
    fn a_sessions_sandbox_removed_behind_the_servers_back_is_replaced_and_said_so() {
        let tools = tools();
        ok(&tools, "run", json!({ "command": "true" }));
        tools.backend.lock().sandboxes.clear();
        let text = ok(&tools, "run", json!({ "command": "true" }));
        assert!(
            text.starts_with(&format!(
                "This session's sandbox {FIRST} no longer exists, so sandbox {SECOND} was created"
            )),
            "{text}"
        );
    }

    #[test]
    fn every_tool_has_a_schema_and_an_unknown_tool_has_none() {
        let tools = tools();
        let definitions = tools.definitions();
        let names: Vec<&str> = definitions
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "run",
                "create",
                "write_file",
                "read_file",
                "list",
                "remove",
                "stop"
            ]
        );
        // The schema states the largest sandbox the machine takes.
        let create = &definitions[1]["inputSchema"]["properties"];
        assert_eq!(create["cpus"]["maximum"], 8);
        assert_eq!(create["cpus"]["minimum"], 1);
        assert_eq!(create["memory_mib"]["maximum"], 8192);
        assert_eq!(create["memory_mib"]["minimum"], 128);
        assert_eq!(create["cpus"]["default"], 2);
        assert_eq!(create["memory_mib"]["default"], 2048);
        // And the size a sandbox gets by default, which a small machine or
        // the environment may have made another.
        let small = super::definitions(Limits {
            max_cpus: 4,
            max_memory_mib: 4096,
            default_cpus: 1,
            default_memory_mib: 1024,
        });
        let create = &small[1]["inputSchema"]["properties"];
        assert_eq!(create["cpus"]["default"], 1);
        assert_eq!(create["memory_mib"]["default"], 1024);
        assert_eq!(create["memory_mib"]["maximum"], 4096);
        for tool in definitions.as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            assert!(tool["description"].as_str().unwrap().len() > 40, "{name}");
            assert!(
                !tool["description"].as_str().unwrap().contains('\n'),
                "{name}"
            );
            assert_eq!(tool["inputSchema"]["type"], "object", "{name}");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{name}");
            let properties = tool["inputSchema"]["properties"].as_object().unwrap();
            for (key, property) in properties {
                assert!(property["type"].is_string(), "{name}.{key}");
                assert!(property["description"].is_string(), "{name}.{key}");
            }
            // The schema and the tool agree on what the arguments are: one
            // the schema does not list is refused by the tool.
            let mut arguments = Map::new();
            arguments.insert("not_an_argument".to_owned(), json!(1));
            let reply = tools.call(name, &arguments).unwrap();
            let listed: Vec<&str> = properties.keys().map(String::as_str).collect();
            for key in &listed {
                assert!(
                    reply.blocks[0].contains(key) || listed.is_empty(),
                    "{name}: {key}"
                );
            }
            assert!(reply.is_error, "{name}");
        }
        assert_eq!(
            definitions[0]["inputSchema"]["properties"]["timeout_seconds"]["maximum"],
            3600
        );
        assert_eq!(
            definitions[0]["inputSchema"]["properties"]["timeout_seconds"]["default"],
            600
        );
        assert_eq!(
            definitions[3]["inputSchema"]["properties"]["max_bytes"]["default"],
            262_144
        );
        assert!(tools.call("exec", &Map::new()).is_none());
    }

    #[test]
    fn durations_read_like_a_sentence() {
        assert_eq!(seconds(0), "0.0s");
        assert_eq!(seconds(340), "0.3s");
        assert_eq!(seconds(12_000), "12.0s");
        assert_eq!(seconds(59_999), "59.9s");
        assert_eq!(seconds(245_000), "4m 05s");
        assert_eq!(
            (vcpus(1), vcpus(2)),
            ("1 vCPU".to_owned(), "2 vCPUs".to_owned())
        );
    }
}
