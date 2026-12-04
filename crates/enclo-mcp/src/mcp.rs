//! `enclo mcp`: a Model Context Protocol server on stdin and stdout, which
//! is how an agent harness such as Claude Code or Codex uses sandboxes.
//!
//! The protocol is JSON-RPC 2.0, one JSON object per line. This file is the
//! protocol and nothing else: it reads lines, answers `initialize`, `ping`
//! and `tools/list` itself, and hands `tools/call` to `tools.rs`, where the
//! tools are. It is written by hand on `serde_json`, since the whole of what
//! a tools-only server needs is five methods.
//!
//! Three rules shape it:
//!
//! - Nothing but protocol messages is ever written to stdout, because one
//!   stray line breaks the client. The server takes the real stdout for
//!   itself when it starts and points descriptor 1 at stderr, so not even a
//!   forgotten `println!` or a child process can write there.
//! - `initialize` and `tools/list` touch nothing on disk and answer at once.
//!   A harness gives a server a few seconds to start, and the server must
//!   start on a machine where enclo is not installed yet, so the first tool
//!   call can say what is missing.
//! - A tool call can wait most of a minute for a command, so calls run on
//!   worker threads and never on the thread that reads. The server keeps
//!   reading meanwhile, answers a `ping` at once, and runs calls for other
//!   sandboxes side by side. More calls than there are workers wait in a
//!   queue for one.
//!
//! When the input closes, calls that are still waiting get a moment to
//! answer and then the server leaves. A harness that ends a server by
//! closing its stdin should not be kept for the rest of a 45 second wait,
//! and nothing is lost by leaving: a command runs in its sandbox whether or
//! not this process is there, and its result is kept for the next session.
//!
//! A line that cannot be parsed is answered with an error under the id of
//! the request when a lenient look at the line finds one, and under `null`
//! otherwise. A harness matches answers to requests by id, so an error
//! under `null` leaves it waiting for its request until its own timeout.
//!
//! What this file leaves out: resources, prompts, logging and every other
//! optional part of the protocol, batches of messages, and cancelling a
//! call. A `notifications/cancelled` is ignored like any notification the
//! server does not know: the call returns when its wait is over, and the
//! command it started runs on in its sandbox until the `stop` tool or its
//! timeout ends it. The sandbox stays up after the server exits, and powers
//! off by its idle timeout.
//!
//! One limit on ids: a number is echoed exactly when it fits in 64 bits,
//! signed or unsigned, which covers every id a harness is known to send. A
//! larger whole number comes back as the nearest floating point number,
//! because that is how `serde_json` holds it.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, Write};
use std::panic::{self, AssertUnwindSafe};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::api::Api;
use crate::tools::{self, Backend, Tools};

/// The protocol revisions this server speaks, newest first. They differ in
/// parts it does not have, so one implementation serves all three.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// The longest line the server reads. A `write_file` call carries up to
/// 5 MiB of text, which JSON can stretch sixfold with escapes.
const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;

/// How many tool calls run at once. Calls past this wait in a queue for a
/// worker. None ever runs on the reading thread, which has to stay free to
/// answer a `ping`.
const MAX_WORKERS: usize = 16;

/// How long the server stays after its input has closed, for calls that are
/// still waiting to answer.
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// How much of each end of a line that was too long is kept, to look for
/// the id of the request in.
const EDGE_BYTES: usize = 512;

/// JSON-RPC's error codes.
const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;

const EXIT_USAGE: u8 = 2;

const USAGE: &str = "\
enclo mcp: the Model Context Protocol server of enclo, for an agent harness.

It speaks JSON-RPC 2.0 on stdin and stdout, one message per line, and is
started by the harness, not by hand. `enclo setup` registers it with Claude
Code and Codex, and `enclo setup --print` shows the entry for any other.

Its tools are run, create, write_file, read_file, push, list, remove, stop
and shutdown. The sandboxes it creates are kept, and left running, when it
exits: `enclo ls` lists them and `enclo rm` removes them.
";

/// What the model is told about this server before it uses a tool. The
/// CPU is the user's machine's, so it is named at run time.
pub fn instructions() -> String {
    let arch = crate::tools::ARCH;
    let builds = match arch {
        "aarch64" => "arm64 (aarch64)",
        "x86_64" => "x64 (x86_64, amd64)",
        other => other,
    };
    format!(
        "\
enclo runs commands in sandboxes. A sandbox is a Wolfi Linux microVM with its own disk. It \
has internet access, and no access to the user's machine, its files or private networks, so it \
is a safe place to run code you do not trust yet. Commands run with bash as `user` in \
/home/user, with passwordless sudo. A sandbox stays up between calls: the first run call boots \
it, and later ones start at once. Files and installed packages always persist. Background \
processes persist while the sandbox is up, and it shuts down after 15 minutes with no command \
running, even if a server in it is still serving. So start a server with \
`nohup CMD > /tmp/server.log 2>&1 &` and use it from later calls. What a background process \
prints after its command returned is discarded unless it is redirected. Several commands can \
run at once. Leave `sandbox` out to use this session's sandbox, which is created on first use, \
at the default size, and kept afterwards. For a large build or test suite, such as a monorepo's \
install and type-check, call create with more cpus and memory_mib before the first run: the \
first sandbox a session creates becomes its sandbox. Installed: Node.js 24 with npm, pnpm, \
bun and deno, Python 3.12 with pip and uv, Go, Rust, Java 21 with Maven and Gradle, Kotlin, \
Ruby, PHP, Elixir, .NET, R, GCC, Clang, CMake, git, gh, ripgrep, jq, Chromium and ffmpeg, and \
Docker with Compose, which starts a few seconds after boot. For another Node.js version, use \
nvm: `nvm install 22`, or `nvm install` where an .nvmrc is, installs it and makes it the node, \
npm and npx of every later command, `nvm use` switches between installed ones, and `nvm use \
system` goes back to the image's. Install more with `sudo apk add`, or with npm or pip, which \
install into ~/.local without sudo. The CPU is {arch}, the user's machine's, so download \
linux {builds} builds: a binary for another CPU does not run, and fails with `Exec format \
error`. The system uses glibc, so most prebuilt Linux binaries for {arch} run as they are. \
Get code in with `git clone`, with write_file, or with push, which copies a directory from the \
user's machine and leaves out what .gitignore does. read_file with `encoding: \"base64\"` \
reads a binary file. To keep a set-up environment, such as a runtime and a project's \
dependencies, for later sessions: create a sandbox with a `name`, set it up, call shutdown, \
and in a later session create with `from` that name, which starts from a copy of its disk. \
list shows named sandboxes in every session. The first sandbox downloads enclo's image, which \
takes a few minutes once: a call that says so is worth repeating a little later. A run call \
waits at most {wait} seconds. A longer command comes back as still running with an exec_id, \
and calling run again with that exec_id waits for more and returns the output since the last \
call. The stop tool ends a command and leaves the sandbox up. The shutdown tool powers the \
sandbox off, and the next run boots it again with its files.",
        wait = crate::tools::RUN_WAIT.as_secs(),
    )
}

/// The server: the protocol in front of the tools.
pub struct Server<B> {
    tools: Tools<B>,
    /// Whether the start-up prune has been started. Once per server.
    pruning: std::sync::atomic::AtomicBool,
}

/// What to do about one line of input.
enum Step {
    /// A notification, a response, or anything else that gets no answer.
    Nothing,
    /// An answer that is ready now.
    Reply(Value),
    /// The answer to `initialize`, after which the server tidies up.
    Initialized(Value),
    /// A tool call, which may take a while.
    Call {
        id: Value,
        name: String,
        arguments: Map<String, Value>,
    },
}

fn result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

/// A name sent by the client, made safe to repeat in an error or a log.
fn shown(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(60).collect()
}

/// The index just past the white space that starts at `at`.
fn skip_space(line: &[u8], mut at: usize) -> usize {
    while line.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

/// The index of the quote that closes the string opened at `open`. A
/// backslash hides the byte after it, whatever that byte is.
fn string_end(line: &[u8], open: usize) -> Option<usize> {
    let mut at = open + 1;
    loop {
        match line.get(at)? {
            b'\\' => at += 2,
            b'"' => return Some(at),
            _ => at += 1,
        }
    }
}

/// Reads an id from the start of `rest`: a string or a number, as JSON-RPC
/// allows, and nothing else.
fn id_value(rest: &[u8]) -> Option<Value> {
    if rest.first() == Some(&b'"') {
        let end = string_end(rest, 0)?;
        return serde_json::from_slice::<Value>(&rest[..=end])
            .ok()
            .filter(Value::is_string);
    }
    let digits = rest
        .iter()
        .take_while(|byte| b"-+.eE0123456789".contains(byte))
        .count();
    serde_json::from_slice::<Value>(&rest[..digits])
        .ok()
        .filter(Value::is_number)
}

/// Finds the `id` of a request in a line that did not parse, or in the
/// start of one that was too long to keep.
///
/// This is not a JSON parser. It walks the line knowing only what a string
/// is and how deep the brackets are, which is enough to find the `"id"` key
/// of the outermost object, wherever the line goes wrong after or before
/// it. What it finds is only ever used to address an error.
fn request_id(line: &[u8]) -> Option<Value> {
    let mut at = skip_space(line, 0);
    if line.get(at) != Some(&b'{') {
        return None;
    }
    at += 1;
    let mut depth = 1usize;
    while at < line.len() {
        match line[at] {
            b'"' => {
                let end = string_end(line, at)?;
                let key = &line[at + 1..end];
                at = end + 1;
                // A string followed by a colon is a key.
                let colon = skip_space(line, at);
                if depth == 1 && key == b"id" && line.get(colon) == Some(&b':') {
                    return id_value(&line[skip_space(line, colon + 1)..]);
                }
            }
            b'{' | b'[' => {
                depth += 1;
                at += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return None;
                }
                at += 1;
            }
            _ => at += 1,
        }
    }
    None
}

/// Finds the `id` of a request in the end of a line that was too long to
/// keep, for a client that writes the id last, as the TypeScript SDK does:
/// `...,"id":7}` and then the end of the line.
///
/// Only the end is known, so there is no telling how deep it is. It is taken
/// for the outermost object when exactly one brace follows the value and the
/// key is not inside a string, where its quotes would be escaped.
fn id_at_end(tail: &[u8]) -> Option<Value> {
    let tail = tail.trim_ascii_end().strip_suffix(b"}")?.trim_ascii_end();
    let start = if tail.last() == Some(&b'"') {
        // Back to the quote that opens the string: the nearest one before
        // the end with an even number of backslashes in front of it.
        let mut at = tail.len() - 1;
        loop {
            at = tail[..at].iter().rposition(|&byte| byte == b'"')?;
            let slashes = tail[..at]
                .iter()
                .rev()
                .take_while(|&&byte| byte == b'\\')
                .count();
            if slashes % 2 == 0 {
                break at;
            }
        }
    } else {
        let digits = tail
            .iter()
            .rev()
            .take_while(|byte| b"-+.eE0123456789".contains(byte))
            .count();
        tail.len() - digits
    };
    let id = id_value(&tail[start..]).filter(|_| start < tail.len())?;
    let before = tail[..start].trim_ascii_end().strip_suffix(b":")?;
    let before = before.trim_ascii_end().strip_suffix(b"\"id\"")?;
    match before.trim_ascii_end().last() {
        Some(b',' | b'{') => Some(id),
        _ => None,
    }
}

fn initialize(params: Option<&Value>) -> Value {
    // The client says which revision it wants. It gets that one when this
    // server speaks it, and otherwise the newest this server speaks, and
    // then decides for itself whether to go on.
    let version = params
        .and_then(|params| params.get("protocolVersion"))
        .and_then(Value::as_str)
        .filter(|asked| PROTOCOL_VERSIONS.contains(asked))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "enclo", "version": env!("CARGO_PKG_VERSION") },
        "instructions": instructions(),
    })
}

impl<B: Backend> Server<B> {
    /// `wait` is how long a `run` call waits for its command.
    pub fn new(backend: B, wait: Duration) -> Server<B> {
        Server {
            tools: Tools::new(backend, wait),
            pruning: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Removes old session sandboxes on a thread of its own, once per
    /// server, after `initialize` has been answered: nothing a client
    /// waits for waits for it.
    fn prune_in_background(self: &Arc<Self>)
    where
        B: 'static,
    {
        if self.pruning.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let server = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("prune".to_owned())
            .spawn(move || {
                if let Err(err) = server.tools.prune() {
                    eprintln!("enclo mcp: pruning old session sandboxes: {err:#}");
                }
            });
    }

    /// Reads one line and decides what it asks for. Does no work that could
    /// take time or touch the disk.
    fn route(&self, line: &[u8]) -> Step {
        let message: Value = match serde_json::from_slice(line) {
            Ok(message) => message,
            Err(err) => {
                // There is no message, so there is no id to read from one.
                // But the client is waiting under the id it sent, so look
                // for it in the line as it is.
                let id = request_id(line).unwrap_or(Value::Null);
                let why = format!("the line is not JSON: {err}");
                return Step::Reply(error(id, PARSE_ERROR, why));
            }
        };
        let Value::Object(mut message) = message else {
            let why = if message.is_array() {
                "batches are not supported: send one JSON object per line"
            } else {
                "a message must be a JSON object"
            };
            return Step::Reply(error(Value::Null, INVALID_REQUEST, why));
        };

        // The parts are taken out of the message, not copied: the arguments
        // of a `write_file` call can be megabytes.
        let id = message.remove("id");
        let method = match message.remove("method") {
            Some(Value::String(method)) => method,
            // A response. This server asks its client nothing, so there is
            // no request of its own to match it with.
            None if message.contains_key("result") || message.contains_key("error") => {
                return Step::Nothing;
            }
            _ => {
                let id = id.filter(|id| id.is_string() || id.is_number());
                return Step::Reply(error(
                    id.unwrap_or(Value::Null),
                    INVALID_REQUEST,
                    "the message has no `method` string",
                ));
            }
        };
        let Some(id) = id else {
            // A notification. `notifications/initialized` needs nothing
            // done, and one this server does not know is ignored, as the
            // protocol says. No notification is ever answered.
            return Step::Nothing;
        };
        if !(id.is_string() || id.is_number()) {
            return Step::Reply(error(
                Value::Null,
                INVALID_REQUEST,
                "`id` must be a string or a number",
            ));
        }

        let mut params = message.remove("params");
        match method.as_str() {
            "initialize" => Step::Initialized(result(id, initialize(params.as_ref()))),
            "ping" => Step::Reply(result(id, json!({}))),
            "tools/list" => Step::Reply(result(id, json!({ "tools": self.tools.definitions() }))),
            "tools/call" => {
                let name = params
                    .as_ref()
                    .and_then(|params| params.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let Some(name) = name else {
                    return Step::Reply(error(
                        id,
                        INVALID_PARAMS,
                        "tools/call needs `params` with the `name` of a tool",
                    ));
                };
                let arguments = params
                    .as_mut()
                    .and_then(|params| params.get_mut("arguments"))
                    .map(Value::take);
                let arguments = match arguments {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(arguments)) => arguments,
                    Some(_) => {
                        return Step::Reply(error(
                            id,
                            INVALID_PARAMS,
                            "the `arguments` of tools/call must be a JSON object",
                        ));
                    }
                };
                Step::Call {
                    id,
                    name,
                    arguments,
                }
            }
            other => Step::Reply(error(
                id,
                METHOD_NOT_FOUND,
                format!("this server has no method {:?}", shown(other)),
            )),
        }
    }

    /// Runs a tool and wraps what it answers. This is the part that waits.
    fn call(&self, id: Value, name: &str, arguments: &Map<String, Value>) -> Value {
        // A bug in a tool must not leave the client waiting for an answer
        // that will never come.
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| self.tools.call(name, arguments)));
        match outcome {
            Ok(Some(reply)) => {
                if reply.is_error {
                    // One line for whoever reads the harness's log of this
                    // server. The model gets the whole message.
                    let first = reply.blocks.first().and_then(|text| text.lines().next());
                    let line: String = first
                        .unwrap_or_default()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(240)
                        .collect();
                    eprintln!("enclo mcp: {line}");
                }
                let content: Vec<Value> = reply
                    .blocks
                    .iter()
                    .map(|text| json!({ "type": "text", "text": text }))
                    .collect();
                result(id, json!({ "content": content, "isError": reply.is_error }))
            }
            Ok(None) => error(
                id,
                INVALID_PARAMS,
                format!(
                    "there is no tool {:?}. tools/list names the ones there are",
                    shown(name)
                ),
            ),
            Err(_) => error(
                id,
                INTERNAL_ERROR,
                "the tool stopped on a bug in enclo. The server's stderr has the details",
            ),
        }
    }

    /// Handles one line from start to finish and returns the answer, if the
    /// line gets one.
    pub fn handle(&self, line: &[u8]) -> Option<Value> {
        match self.route(line) {
            Step::Nothing => None,
            Step::Reply(reply) | Step::Initialized(reply) => Some(reply),
            Step::Call {
                id,
                name,
                arguments,
            } => Some(self.call(id, &name, &arguments)),
        }
    }
}

/// The one writer to the client. Every message goes out whole, on a line of
/// its own, whichever thread sends it.
struct Outbox {
    sink: Mutex<Box<dyn Write + Send>>,
}

impl Outbox {
    fn send(&self, message: &Value) -> io::Result<()> {
        // `to_vec` never puts a line break in its output: the ones inside
        // strings are escaped.
        let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
        line.push(b'\n');
        let mut sink = self.sink.lock().unwrap_or_else(|p| p.into_inner());
        sink.write_all(&line)?;
        sink.flush()
    }
}

/// What reading one line found.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    Whole,
    /// Longer than the limit. It was read to its end and thrown away, all
    /// but its first and last [`EDGE_BYTES`], which are kept to look for
    /// the id of the request in.
    TooLong {
        head: Vec<u8>,
        tail: Vec<u8>,
    },
    /// The input is closed and nothing is left.
    End,
}

/// Reads up to the next line break into `line`, without ever holding more
/// than `max` bytes of it.
fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>, max: usize) -> io::Result<Line> {
    line.clear();
    // The two ends of a line that turned out to be too long.
    let mut edges: Option<(Vec<u8>, Vec<u8>)> = None;
    loop {
        let buffered = match input.fill_buf() {
            Ok(buffered) => buffered,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if buffered.is_empty() {
            // A last line with no line break after it is still a line.
            return Ok(match (edges, line.is_empty()) {
                (Some((head, tail)), _) => Line::TooLong { head, tail },
                (None, true) => Line::End,
                (None, false) => Line::Whole,
            });
        }
        let (take, ended) = match buffered.iter().position(|&byte| byte == b'\n') {
            Some(at) => (at + 1, true),
            None => (buffered.len(), false),
        };
        let chunk = &buffered[..take];
        if edges.is_none() && line.len() + take > max {
            // What was read so far is the start of both ends.
            let mut head = std::mem::take(line);
            let tail = head[head.len().saturating_sub(EDGE_BYTES)..].to_vec();
            head.truncate(EDGE_BYTES);
            edges = Some((head, tail));
        }
        match &mut edges {
            Some((head, tail)) => {
                let room = EDGE_BYTES - head.len();
                head.extend_from_slice(&chunk[..chunk.len().min(room)]);
                // Keep the last bytes seen so far, and no more.
                tail.extend_from_slice(&chunk[chunk.len().saturating_sub(EDGE_BYTES)..]);
                let extra = tail.len().saturating_sub(EDGE_BYTES);
                tail.drain(..extra);
            }
            None => line.extend_from_slice(chunk),
        }
        input.consume(take);
        if ended {
            return Ok(match edges {
                Some((head, tail)) => Line::TooLong { head, tail },
                None => Line::Whole,
            });
        }
    }
}

/// A tool call that is waiting for a worker.
struct Pending {
    id: Value,
    name: String,
    arguments: Map<String, Value>,
}

/// The calls waiting for a worker, and how many workers there are. One lock
/// covers both, so a worker cannot decide to leave at the moment a call is
/// queued for it.
#[derive(Default)]
struct Queue {
    waiting: VecDeque<Pending>,
    workers: usize,
}

/// What a worker needs: the server to run calls on, the way out for their
/// answers, and the queue.
struct Pool<B> {
    server: Arc<Server<B>>,
    outbox: Arc<Outbox>,
    queue: Arc<Mutex<Queue>>,
}

impl<B> Clone for Pool<B> {
    fn clone(&self) -> Pool<B> {
        Pool {
            server: Arc::clone(&self.server),
            outbox: Arc::clone(&self.outbox),
            queue: Arc::clone(&self.queue),
        }
    }
}

impl<B: Backend + 'static> Pool<B> {
    fn queue(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Hands a call to the workers and returns at once. The reading thread
    /// calls this and never runs a call itself: one that did would hold back
    /// every message behind it, a `ping` included, for as long as the call
    /// waits for its command.
    fn submit(&self, call: Pending) -> io::Result<()> {
        let another = {
            let mut queue = self.queue();
            queue.waiting.push_back(call);
            let another = queue.workers < MAX_WORKERS;
            if another {
                queue.workers += 1;
            }
            another
        };
        if !another {
            return Ok(());
        }
        let pool = self.clone();
        let Err(err) = thread::Builder::new().spawn(move || pool.work()) else {
            return Ok(());
        };
        eprintln!("enclo mcp: could not start a thread: {err}");
        // With other workers running, one of them takes the call. With
        // none, nothing ever would, so whatever waits is answered now.
        let stranded: Vec<Pending> = {
            let mut queue = self.queue();
            queue.workers -= 1;
            if queue.workers == 0 {
                queue.waiting.drain(..).collect()
            } else {
                Vec::new()
            }
        };
        for call in stranded {
            let why = "enclo could not start a thread for the call";
            self.outbox.send(&error(call.id, INTERNAL_ERROR, why))?;
        }
        Ok(())
    }

    /// A worker: runs queued calls until there are none.
    fn work(&self) {
        loop {
            let call = {
                let mut queue = self.queue();
                match queue.waiting.pop_front() {
                    Some(call) => call,
                    None => {
                        queue.workers -= 1;
                        return;
                    }
                }
            };
            // A failure to write means the client is gone, and the reading
            // thread finds that out itself.
            let answer = self.server.call(call.id, &call.name, &call.arguments);
            let _ = self.outbox.send(&answer);
        }
    }

    /// Waits until every call has been answered, or `grace` has passed.
    fn drain(&self, grace: Duration) {
        let deadline = Instant::now() + grace;
        loop {
            let idle = {
                let queue = self.queue();
                queue.workers == 0 && queue.waiting.is_empty()
            };
            if idle || Instant::now() >= deadline {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Serves a client until its input ends: reads lines from `input` and writes
/// the answers to `output`.
pub fn serve<B: Backend + 'static>(
    server: Arc<Server<B>>,
    input: impl BufRead,
    output: impl Write + Send + 'static,
) -> io::Result<()> {
    serve_lines(server, input, output, MAX_LINE_BYTES, CLOSE_GRACE)
}

fn serve_lines<B: Backend + 'static>(
    server: Arc<Server<B>>,
    mut input: impl BufRead,
    output: impl Write + Send + 'static,
    max_line: usize,
    grace: Duration,
) -> io::Result<()> {
    let outbox = Arc::new(Outbox {
        sink: Mutex::new(Box::new(output)),
    });
    let pool = Pool {
        server: Arc::clone(&server),
        outbox: Arc::clone(&outbox),
        queue: Arc::new(Mutex::new(Queue::default())),
    };
    let mut line = Vec::new();
    let served = loop {
        match read_line(&mut input, &mut line, max_line) {
            Ok(Line::Whole) => {}
            Ok(Line::End) => break Ok(()),
            Ok(Line::TooLong { head, tail }) => {
                let why = format!("a line longer than {max_line} bytes was thrown away");
                eprintln!("enclo mcp: {why}");
                // Most clients write the id first, and some write it last.
                let id = request_id(&head)
                    .or_else(|| id_at_end(&tail))
                    .unwrap_or(Value::Null);
                if let Err(err) = outbox.send(&error(id, INVALID_REQUEST, why)) {
                    break Err(err);
                }
                continue;
            }
            Err(err) => break Err(err),
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let sent = match server.route(&line) {
            Step::Nothing => Ok(()),
            Step::Reply(reply) => outbox.send(&reply),
            Step::Initialized(reply) => {
                let sent = outbox.send(&reply);
                server.prune_in_background();
                sent
            }
            Step::Call {
                id,
                name,
                arguments,
            } => pool.submit(Pending {
                id,
                name,
                arguments,
            }),
        };
        if let Err(err) = sent {
            break Err(err);
        }
    };
    // The input is closed. A call that is about to answer gets to, and one
    // that is waiting out a long command does not keep the server: see the
    // top of the file. The workers left behind end with the process.
    pool.drain(grace);
    served
}

/// Takes the process's stdout for the protocol and points descriptor 1 at
/// stderr, so anything else that writes to "stdout" cannot reach the client.
#[cfg(unix)]
fn private_stdout() -> io::Result<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: both calls only touch the descriptor table. The new
    // descriptor is checked before it is wrapped, and nothing else owns it.
    // It is close-on-exec, so the supervisors this server starts, which
    // outlive it, do not hold the client's pipe open after it is gone.
    unsafe {
        let own = libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3);
        if own < 0 {
            return Err(io::Error::last_os_error());
        }
        // If stderr is closed this fails and descriptor 1 stays as it was.
        // Nothing in enclo writes to it, so that is a guard lost, not a bug.
        libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO);
        Ok(File::from_raw_fd(own))
    }
}

/// Takes the process's stdout handle for the protocol, as a copy no child
/// inherits, and makes stderr's handle the process's stdout, so anything
/// else that writes to "stdout" cannot reach the client.
#[cfg(windows)]
fn private_stdout() -> io::Result<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows_sys::Win32::System::Console::{STD_OUTPUT_HANDLE, SetStdHandle};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let stdout = io::stdout().as_raw_handle();
    let mut own = std::ptr::null_mut();
    // SAFETY: valid handles, and a place for the copy, which is not
    // inheritable.
    let done = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            stdout,
            GetCurrentProcess(),
            &mut own,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if done == 0 || own.is_null() {
        return Err(io::Error::last_os_error());
    }
    // If stderr is not there, stdout stays as it was. Nothing in enclo
    // writes to it, so that is a guard lost, not a bug.
    // SAFETY: a handle the process has, made its stdout.
    unsafe { SetStdHandle(STD_OUTPUT_HANDLE, io::stderr().as_raw_handle()) };
    // SAFETY: DuplicateHandle made it, and nothing else owns it.
    Ok(unsafe { File::from_raw_handle(own) })
}

/// `enclo mcp`: serves the harness on the other end of stdin and stdout
/// until it closes them.
pub fn run(args: &[String]) -> ExitCode {
    match args {
        [] => {}
        [flag] if flag == "--help" || flag == "-h" => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("enclo: `enclo mcp` takes no arguments. Run `enclo mcp --help` for more.");
            return ExitCode::from(EXIT_USAGE);
        }
    }
    let output = match private_stdout() {
        Ok(output) => output,
        Err(err) => {
            eprintln!("enclo mcp: stdout is not usable: {err}");
            return ExitCode::FAILURE;
        }
    };
    if std::io::IsTerminal::is_terminal(&io::stdin()) {
        eprintln!(
            "enclo mcp: waiting for JSON-RPC on stdin. This server is started by an agent \
             harness: `enclo setup` registers it, and `enclo mcp --help` says more."
        );
    }
    let program = match std::env::current_exe() {
        Ok(program) => program,
        Err(err) => {
            eprintln!("enclo mcp: cannot find its own program, to start the daemon: {err}");
            return ExitCode::FAILURE;
        }
    };
    let server = Arc::new(Server::new(Api::new(program), tools::RUN_WAIT));
    match serve(server, io::stdin().lock(), output) {
        Ok(()) => ExitCode::SUCCESS,
        // The client went away without closing stdin first. Not an error.
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("enclo mcp: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use enclo_sys::UnixStream;
    use std::io::{BufReader, Cursor};
    use std::sync::Condvar;
    use std::time::Instant;

    use super::*;
    use crate::exec::Status;
    use crate::fake::Fake;

    const FIRST: &str = "sb_aaaaaaaa";

    fn server() -> Server<Fake> {
        Server::new(Fake::default(), Duration::ZERO)
    }

    /// Sends one message and returns the answer.
    fn ask(server: &Server<Fake>, message: Value) -> Value {
        server
            .handle(message.to_string().as_bytes())
            .expect("a request is answered")
    }

    fn request(id: u64, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn call(server: &Server<Fake>, tool: &str, arguments: Value) -> Value {
        let params = json!({ "name": tool, "arguments": arguments });
        ask(server, request(7, "tools/call", params))
    }

    /// The text of the first block of a tool result that must not be an error.
    fn text_of(reply: &Value) -> &str {
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply["result"]["content"][0]["text"].as_str().unwrap()
    }

    /// A sink the test can read while the server still holds it.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        /// Every line written so far, parsed. Panics if one is not JSON.
        fn messages(&self) -> Vec<Value> {
            let bytes = self.0.lock().unwrap().clone();
            String::from_utf8(bytes)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("{line:?}")))
                .collect()
        }
    }

    /// Feeds lines to a server and returns what it wrote. Nothing here
    /// waits on a command, so the grace is only ever a ceiling.
    fn converse(server: Server<Fake>, input: &[u8], max_line: usize) -> Vec<Value> {
        let output = Shared::default();
        serve_lines(
            Arc::new(server),
            Cursor::new(input.to_vec()),
            output.clone(),
            max_line,
            Duration::from_secs(30),
        )
        .unwrap();
        output.messages()
    }

    #[test]
    fn initialize_is_answered_before_the_prune_and_the_prune_runs_once() {
        let fake = Fake::default();
        let (open, gate) = std::sync::mpsc::channel();
        *fake.prune_gate.lock().unwrap() = Some(Arc::new(Mutex::new(gate)));
        let server = Arc::new(Server::new(fake, Duration::from_secs(1)));
        let output = Shared::default();
        let input = [
            request(1, "initialize", json!({})).to_string(),
            request(2, "initialize", json!({})).to_string(),
            request(3, "ping", Value::Null).to_string(),
        ]
        .join("\n")
            + "\n";
        // The gate is shut: a prune that held up the server would hang here.
        serve_lines(
            Arc::clone(&server),
            Cursor::new(input.into_bytes()),
            output.clone(),
            MAX_LINE_BYTES,
            Duration::from_millis(100),
        )
        .unwrap();
        assert_eq!(output.messages().len(), 3);
        assert_eq!(server.tools.backend().lock().pruned, 0);
        open.send(()).unwrap();
        open.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.tools.backend().lock().pruned == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(50));
        assert_eq!(server.tools.backend().lock().pruned, 1);
    }

    #[test]
    fn initialize_answers_with_the_version_asked_for_when_it_is_known() {
        let server = server();
        for version in PROTOCOL_VERSIONS {
            let params = json!({
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" },
            });
            let reply = ask(&server, request(1, "initialize", params));
            assert_eq!(reply["jsonrpc"], "2.0");
            assert_eq!(reply["id"], 1);
            assert_eq!(reply["result"]["protocolVersion"], version);
        }
        for params in [
            json!({ "protocolVersion": "1999-01-01" }),
            json!({}),
            Value::Null,
        ] {
            let reply = ask(&server, request(1, "initialize", params));
            assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
        }

        let reply = ask(&server, request(1, "initialize", json!({})));
        let result = &reply["result"];
        assert!(result["capabilities"]["tools"].is_object());
        assert_eq!(result["serverInfo"]["name"], "enclo");
        assert_eq!(result["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        let instructions = result["instructions"].as_str().unwrap();
        for words in [
            "Wolfi Linux microVM",
            "internet access",
            "no access to the user's machine",
            "persist",
            "stays up between calls",
            "15 minutes",
            "nohup",
            "Several commands can run at once",
            "sudo apk add",
            "/home/user",
            "glibc",
            "git clone",
            "write_file",
            "Docker",
            "downloads",
            "exec_id",
            "The stop tool",
            "The shutdown tool",
            "bash",
            "nvm install",
            "nvm use",
            "Exec format error",
            crate::tools::ARCH,
            "memory_mib",
            "`name`",
            "`from`",
        ] {
            assert!(
                instructions.contains(words),
                "{words:?} is not in the instructions"
            );
        }
        let wait = format!("at most {} seconds", tools::RUN_WAIT.as_secs());
        assert!(
            instructions.contains(&wait),
            "the instructions and the wait disagree"
        );
        // Starting up asked nothing of the machine.
        let inner = server.tools.backend().lock();
        assert!(inner.sandboxes.is_empty() && inner.execs.is_empty());
    }

    #[test]
    fn ping_and_tools_list_answer_without_touching_anything() {
        let server = server();
        assert_eq!(
            ask(&server, request(2, "ping", Value::Null)),
            json!({ "jsonrpc": "2.0", "id": 2, "result": {} })
        );
        let reply = ask(
            &server,
            json!({ "jsonrpc": "2.0", "id": "abc", "method": "tools/list" }),
        );
        assert_eq!(reply["id"], "abc");
        let names: Vec<&str> = reply["result"]["tools"]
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
                "push",
                "list",
                "remove",
                "stop",
                "shutdown"
            ]
        );
        assert!(reply["result"]["tools"][0]["inputSchema"]["properties"]["command"].is_object());
        // The schema states the machine's limits, which the server learns
        // without touching the disk.
        let create = &reply["result"]["tools"][1]["inputSchema"]["properties"];
        assert_eq!(create["cpus"]["maximum"], 8);
        assert_eq!(create["memory_mib"]["maximum"], 8192);
        assert!(server.tools.backend().lock().sandboxes.is_empty());
    }

    #[test]
    fn notifications_are_never_answered_and_never_run_anything() {
        let server = server();
        for message in [
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": { "requestId": 3 } }),
            json!({ "jsonrpc": "2.0", "method": "notifications/made_up" }),
            // A request method sent as a notification is still only that.
            json!({ "jsonrpc": "2.0", "method": "tools/call",
                    "params": { "name": "run", "arguments": { "command": "true" } } }),
            json!({ "jsonrpc": "2.0", "method": "no/such/method" }),
            // A response to a request this server never made.
            json!({ "jsonrpc": "2.0", "id": 9, "result": {} }),
            json!({ "jsonrpc": "2.0", "id": 9, "error": { "code": -1, "message": "x" } }),
        ] {
            assert_eq!(
                server.handle(message.to_string().as_bytes()),
                None,
                "{message}"
            );
        }
        assert!(server.tools.backend().lock().sandboxes.is_empty());
    }

    #[test]
    fn an_unknown_method_is_error_32601_with_the_requests_id() {
        let server = server();
        for id in [json!(5), json!("five"), json!(-1), json!(1.5)] {
            let message = json!({ "jsonrpc": "2.0", "id": id, "method": "resources/list" });
            let reply = ask(&server, message);
            assert_eq!(reply["id"], id);
            assert_eq!(reply["error"]["code"], -32601);
            assert!(
                reply["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("resources/list")
            );
            assert!(reply.get("result").is_none());
        }
    }

    #[test]
    fn a_malformed_line_is_error_32700_and_other_shapes_are_32600() {
        let server = server();
        for (line, id) in [
            (&b"{not json"[..], Value::Null),
            (b"\xff\xfe", Value::Null),
            (b"nul", Value::Null),
            // Cut short, but far enough to say whose answer the error is.
            (b"{\"id\": 1,", json!(1)),
        ] {
            let reply = server.handle(line).unwrap();
            assert_eq!(reply["error"]["code"], -32700, "{line:?}");
            assert_eq!(reply["id"], id, "{line:?}");
            assert_eq!(reply["jsonrpc"], "2.0");
        }
        for (message, why) in [
            (
                json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }]),
                "batches",
            ),
            (json!("ping"), "JSON object"),
            (json!(42), "JSON object"),
            (json!({ "jsonrpc": "2.0", "id": 1 }), "no `method`"),
            (
                json!({ "jsonrpc": "2.0", "id": 1, "method": 5 }),
                "no `method`",
            ),
            (
                json!({ "jsonrpc": "2.0", "id": null, "method": "ping" }),
                "`id` must be",
            ),
            (
                json!({ "jsonrpc": "2.0", "id": [1], "method": "ping" }),
                "`id` must be",
            ),
            (
                json!({ "jsonrpc": "2.0", "id": true, "method": "ping" }),
                "`id` must be",
            ),
        ] {
            let reply = ask(&server, message.clone());
            assert_eq!(reply["error"]["code"], -32600, "{message}");
            assert!(
                reply["error"]["message"].as_str().unwrap().contains(why),
                "{reply}"
            );
        }
        // A message with an id and no method is answered under that id.
        let reply = ask(&server, json!({ "jsonrpc": "2.0", "id": 4 }));
        assert_eq!(reply["id"], 4);
    }

    #[test]
    fn a_line_that_does_not_parse_is_answered_under_the_id_it_carries() {
        let server = server();
        // Half of a surrogate pair, which a Node client's JSON.stringify
        // writes for a string cut inside one. Not JSON, and the harness is
        // waiting for an answer to request 777.
        let line = br#"{"jsonrpc":"2.0","id":777,"method":"tools/call","params":{"name":"write_file","arguments":{"path":"/root/s.txt","content":"a\ud83eb"}}}"#;
        let reply = server.handle(line).unwrap();
        assert_eq!(reply["error"]["code"], -32700);
        assert_eq!(reply["id"], 777);
        assert!(server.tools.backend().lock().sandboxes.is_empty());

        // The id comes last, as the TypeScript SDK writes it, after the
        // part that does not parse and after ids that are not the request's.
        let line = br#"{"method":"tools/call","params":{"id":1,"arguments":{"id":"inner","content":"\ud83e \"id\":2 }"}},"jsonrpc":"2.0","id":"abc-9"}"#;
        let reply = server.handle(line).unwrap();
        assert_eq!(reply["error"]["code"], -32700);
        assert_eq!(reply["id"], "abc-9");

        for (line, id) in [
            (&br#"{"id": 12 , "method": "x", "params": {"#[..], json!(12)),
            (br#"  {"id":-3,"method":"x","params":nope}"#, json!(-3)),
            (
                br#"{"id":"with \"quotes\" and } braces","method":}"#,
                json!("with \"quotes\" and } braces"),
            ),
            (br#"{"id":1.5,"method":"x",,}"#, json!(1.5)),
            // Nothing that can be an id: answered under null, as before.
            (br#"{"id":null,"method":}"#, Value::Null),
            (br#"{"id":[1],"method":}"#, Value::Null),
            (br#"{"id":true,"method":}"#, Value::Null),
            (br#"{"params":{"id":5},"method":}"#, Value::Null),
            (br#"{"method":"id","params":]}"#, Value::Null),
            (br#"[{"id":5}"#, Value::Null),
            (br#"{"id":"never closed"#, Value::Null),
            (br#"{"id"#, Value::Null),
            (b"", Value::Null),
        ] {
            assert_eq!(
                request_id(line).unwrap_or(Value::Null),
                id,
                "{}",
                String::from_utf8_lossy(line)
            );
        }
    }

    #[test]
    fn a_line_too_long_to_keep_is_answered_under_its_id_from_either_end() {
        let pad = "x".repeat(5000);
        let mut input = Vec::new();
        // The id first, as most clients write it.
        input.extend(
            format!("{{\"jsonrpc\":\"2.0\",\"id\":31337,\"method\":\"ping\",\"pad\":\"{pad}\"}}\n")
                .as_bytes(),
        );
        // The id last.
        input.extend(
            format!(
                "{{\"method\":\"ping\",\"pad\":\"{pad}\",\"jsonrpc\":\"2.0\",\"id\":\"last\"}}\r\n"
            )
            .as_bytes(),
        );
        // An id that is not the request's at the end: nested one deeper.
        input.extend(
            format!("{{\"method\":\"ping\",\"pad\":\"{pad}\",\"params\":{{\"id\":5}}}}\n")
                .as_bytes(),
        );
        // And one that only looks like a key, inside a string.
        input.extend(format!("{{\"method\":\"ping\",\"pad\":\"{pad} ,\\\"id\\\":6}}\n").as_bytes());
        input.extend(b"{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"ping\"}\n");

        let replies = converse(server(), &input, 4096);
        let summary: Vec<(Value, Value)> = replies
            .iter()
            .map(|reply| (reply["id"].clone(), reply["error"]["code"].clone()))
            .collect();
        assert_eq!(
            summary,
            [
                (json!(31337), json!(-32600)),
                (json!("last"), json!(-32600)),
                (Value::Null, json!(-32600)),
                (Value::Null, json!(-32600)),
                (json!(8), Value::Null),
            ]
        );

        assert_eq!(id_at_end(b",\"id\" : 7 } \n"), Some(json!(7)));
        assert_eq!(id_at_end(b"{\"id\":\"a\\\"b\"}"), Some(json!("a\"b")));
        for not_one in [
            &b",\"id\":7}}"[..],
            b",\"id\":7",
            b"\\\"id\\\":7}",
            b"\"x\":\"id\":7}",
            b",\"id\":}",
            b",\"id\":true}",
            b"}",
            b"",
        ] {
            assert_eq!(
                id_at_end(not_one),
                None,
                "{}",
                String::from_utf8_lossy(not_one)
            );
        }
    }

    #[test]
    fn ids_that_fit_in_64_bits_are_echoed_exactly() {
        let server = server();
        for id in [
            "0",
            "9007199254740993",
            "18446744073709551615",
            "-9223372036854775808",
            "\"\"",
            "\"a \\\" quote\"",
        ] {
            let line = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"ping\"}}");
            let reply = server.handle(line.as_bytes()).unwrap();
            assert_eq!(reply["id"].to_string(), id, "{line}");
        }
    }

    #[test]
    fn a_tool_call_returns_text_content_that_names_the_sandbox() {
        let server = server();
        let reply = call(&server, "run", json!({ "command": "echo hi" }));
        assert_eq!(reply["id"], 7);
        let content = reply["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
        let text = text_of(&reply);
        assert!(
            text.contains(&format!("sandbox {FIRST}, exec 1: exit code 0")),
            "{text}"
        );
        assert!(text.contains("ran: echo hi"), "{text}");

        // Arguments may be left out by a tool that needs none.
        let reply = ask(&server, request(8, "tools/call", json!({ "name": "list" })));
        assert!(text_of(&reply).contains(FIRST));
        let reply = ask(
            &server,
            request(
                8,
                "tools/call",
                json!({ "name": "list", "arguments": null }),
            ),
        );
        assert!(text_of(&reply).contains(FIRST));
    }

    #[test]
    fn a_command_that_fails_is_not_an_error_and_a_tool_that_fails_is() {
        let server = server();
        server
            .tools
            .backend()
            .plan(b"", b"boom\n", Some((Status::Exited, 2)));
        let reply = call(&server, "run", json!({ "command": "false" }));
        let text = text_of(&reply);
        assert!(
            text.contains("exit code 2") && text.contains("boom"),
            "{text}"
        );

        let reply = call(&server, "read_file", json!({ "path": "/nope" }));
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            text,
            format!("read_file failed: /nope does not exist in sandbox {FIRST}")
        );
        assert!(reply.get("error").is_none());
    }

    #[test]
    fn bad_arguments_are_a_tool_error_the_model_can_read() {
        let server = server();
        for (tool, arguments, why) in [
            ("run", json!({}), "`command` is required"),
            ("run", json!({ "command": 5 }), "`command` must be a string"),
            (
                "run",
                json!({ "command": "x", "timeout_seconds": 99999 }),
                "between 1 and 3600",
            ),
            (
                "run",
                json!({ "command": "x", "sandbox": "../../etc" }),
                "is not a sandbox id",
            ),
            (
                "write_file",
                json!({ "path": "relative", "content": "" }),
                "must be absolute",
            ),
            (
                "read_file",
                json!({ "path": "/x", "bytes": 5 }),
                "no argument `bytes`",
            ),
            ("remove", json!({}), "`sandbox` is required"),
            ("create", json!({ "cpus": "many" }), "whole number"),
        ] {
            let reply = call(&server, tool, arguments);
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(why), "{tool}: {text}");
            assert!(reply.get("error").is_none());
        }
        assert!(server.tools.backend().lock().sandboxes.is_empty());
    }

    #[test]
    fn an_unknown_tool_and_a_malformed_call_are_error_32602() {
        let server = server();
        let reply = call(&server, "exec\u{1b}[2J", json!({}));
        assert_eq!(reply["error"]["code"], -32602);
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("there is no tool \"exec[2J\""),
            "{message}"
        );

        for params in [
            Value::Null,
            json!({}),
            json!({ "name": 5 }),
            json!(["run"]),
            json!({ "name": "run", "arguments": "echo hi" }),
            json!({ "name": "run", "arguments": ["echo", "hi"] }),
        ] {
            let reply = ask(&server, request(3, "tools/call", params.clone()));
            assert_eq!(reply["error"]["code"], -32602, "{params}");
            assert_eq!(reply["id"], 3);
        }
        assert!(server.tools.backend().lock().execs.is_empty());
    }

    #[test]
    fn a_file_round_trip_through_the_protocol_is_exact() {
        let server = server();
        let content =
            "line one\n\"quoted\" 'single' $HOME \\ back\u{2028}slash\ncaf\u{e9} \u{1f980}\n";
        let reply = call(
            &server,
            "write_file",
            json!({ "path": "/root/a b.txt", "content": content }),
        );
        assert!(text_of(&reply).contains(&format!("wrote {} bytes", content.len())));
        let reply = call(&server, "read_file", json!({ "path": "/root/a b.txt" }));
        let blocks = reply["result"]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0]["text"].as_str().unwrap().contains(FIRST));
        assert_eq!(blocks[1], json!({ "type": "text", "text": content }));
    }

    #[test]
    fn a_tool_that_panics_is_error_32603_and_the_server_goes_on() {
        let server = server();
        server.tools.backend().lock().explode = true;
        let reply = call(&server, "list", json!({}));
        assert_eq!(reply["error"]["code"], -32603);
        assert_eq!(reply["id"], 7);
        server.tools.backend().lock().explode = false;
        assert!(text_of(&call(&server, "list", json!({}))).contains("no sandboxes"));
    }

    #[test]
    fn the_server_keeps_working_after_lines_it_cannot_use() {
        let mut input = Vec::new();
        input.extend(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n");
        input.extend(b"\n   \n");
        input.extend(b"this is not json\n");
        input.extend(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n");
        input.extend(b"\xff\xfe\xfd\n");
        input.extend(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"nope\"}\r\n");
        input.extend(
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\",\"pad\":\"{}\"}}\n",
                "x".repeat(5000)
            )
            .as_bytes(),
        );
        input.extend(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/list\"}\n");
        // The last line has no line break after it.
        input.extend(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"ping\"}");

        let replies = converse(server(), &input, 4096);
        let summary: Vec<(Value, Value)> = replies
            .iter()
            .map(|reply| (reply["id"].clone(), reply["error"]["code"].clone()))
            .collect();
        assert_eq!(
            summary,
            [
                (json!(1), Value::Null),
                (Value::Null, json!(-32700)),
                (Value::Null, json!(-32700)),
                (json!(2), json!(-32601)),
                // The line that was too long: read to its end, thrown away,
                // and answered under the id found in what was kept of it.
                (json!(3), json!(-32600)),
                (json!(4), Value::Null),
                (json!(5), Value::Null),
            ]
        );
        for reply in &replies {
            assert_eq!(reply["jsonrpc"], "2.0");
            assert!(
                reply.get("result").is_some() != reply.get("error").is_some(),
                "{reply}"
            );
        }
    }

    #[test]
    fn every_tool_call_sent_before_the_input_closes_is_answered() {
        let mut input = String::new();
        for id in 1..=40 {
            let arguments = json!({ "command": format!("echo {id}") });
            let message = request(
                id,
                "tools/call",
                json!({ "name": "run", "arguments": arguments }),
            );
            input.push_str(&format!("{message}\n"));
        }
        let replies = converse(server(), input.as_bytes(), MAX_LINE_BYTES);
        let mut ids: Vec<u64> = replies.iter().map(|r| r["id"].as_u64().unwrap()).collect();
        ids.sort_unstable();
        assert_eq!(ids, (1..=40).collect::<Vec<u64>>());
        // They ran side by side, in one session sandbox, one exec each.
        let mut execs = Vec::new();
        for reply in &replies {
            let text = text_of(reply);
            let before = format!("sandbox {FIRST}, exec ");
            let rest = &text[text.find(&before).expect(text) + before.len()..];
            let number: String = rest.chars().take_while(char::is_ascii_digit).collect();
            execs.push(number.parse::<u64>().unwrap());
        }
        execs.sort_unstable();
        assert_eq!(execs, (1..=40).collect::<Vec<u64>>());
    }

    #[test]
    fn a_ping_is_answered_while_a_tool_call_waits() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let fake = Fake {
            gate: Some(Arc::clone(&gate)),
            ..Fake::default()
        };
        let server = Arc::new(Server::new(fake, Duration::ZERO));
        let (mut client, theirs) = UnixStream::pair().unwrap();
        let output = Shared::default();
        let serving = {
            let output = output.clone();
            thread::spawn(move || serve(server, BufReader::new(theirs), output))
        };

        let run = request(
            1,
            "tools/call",
            json!({ "name": "run", "arguments": { "command": "x" } }),
        );
        writeln!(client, "{run}").unwrap();
        writeln!(client, "{}", request(2, "ping", Value::Null)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while output.messages().is_empty() {
            assert!(Instant::now() < deadline, "the ping was not answered");
            thread::sleep(Duration::from_millis(5));
        }
        // The call is still held at the gate, so the only answer is the ping's.
        assert_eq!(
            output.messages(),
            [json!({ "jsonrpc": "2.0", "id": 2, "result": {} })]
        );

        // Closing the input does not drop a call that is about to answer.
        drop(client);
        thread::sleep(Duration::from_millis(30));
        assert_eq!(output.messages().len(), 1);
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        serving.join().unwrap().unwrap();
        let messages = output.messages();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1]["id"], 1);
        assert!(text_of(&messages[1]).contains("exit code 0"));
    }

    /// A server whose tool calls all wait at a gate, a client connected to
    /// it, and what it has written so far.
    type Gate = Arc<(Mutex<bool>, Condvar)>;
    fn gated(grace: Duration) -> (Gate, UnixStream, Shared, thread::JoinHandle<io::Result<()>>) {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let fake = Fake {
            gate: Some(Arc::clone(&gate)),
            ..Fake::default()
        };
        let server = Arc::new(Server::new(fake, Duration::ZERO));
        let (client, theirs) = UnixStream::pair().unwrap();
        let output = Shared::default();
        let serving = {
            let output = output.clone();
            thread::spawn(move || {
                serve_lines(
                    server,
                    BufReader::new(theirs),
                    output,
                    MAX_LINE_BYTES,
                    grace,
                )
            })
        };
        (gate, client, output, serving)
    }

    #[test]
    fn more_calls_than_workers_never_hold_back_a_ping() {
        let (gate, mut client, output, serving) = gated(Duration::from_secs(30));
        // More calls than there are workers, all of them waiting, as twenty
        // run calls for slow commands would.
        let calls = MAX_WORKERS as u64 + 4;
        for id in 1..=calls {
            let arguments = json!({ "command": format!("sleep 2; echo {id}") });
            let run = request(
                id,
                "tools/call",
                json!({ "name": "run", "arguments": arguments }),
            );
            writeln!(client, "{run}").unwrap();
        }
        // Sent after all of them. The call past the limit used to run on the
        // thread that reads, and this then waited for it.
        writeln!(client, "{}", request(900, "ping", Value::Null)).unwrap();
        writeln!(client, "{}", request(901, "tools/list", Value::Null)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while output.messages().len() < 2 {
            assert!(Instant::now() < deadline, "the ping was not answered");
            thread::sleep(Duration::from_millis(5));
        }
        let early: Vec<Value> = output.messages().iter().map(|m| m["id"].clone()).collect();
        assert_eq!(early, [json!(900), json!(901)]);

        // Every call is answered once the commands end, queued ones too.
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        drop(client);
        serving.join().unwrap().unwrap();
        let mut ids: Vec<u64> = output
            .messages()
            .iter()
            .map(|m| m["id"].as_u64().unwrap())
            .filter(|&id| id < 900)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, (1..=calls).collect::<Vec<u64>>());
        for message in output.messages() {
            assert!(message.get("error").is_none(), "{message}");
        }
    }

    #[test]
    fn closing_the_input_ends_the_server_though_a_call_still_waits() {
        // The gate stays shut: the call is waiting out a long command.
        let grace = Duration::from_millis(150);
        let (gate, mut client, output, serving) = gated(grace);
        let run = request(
            1,
            "tools/call",
            json!({ "name": "run", "arguments": { "command": "sleep 100" } }),
        );
        writeln!(client, "{run}").unwrap();
        writeln!(client, "{}", request(2, "ping", Value::Null)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while output.messages().is_empty() {
            assert!(Instant::now() < deadline, "the ping was not answered");
            thread::sleep(Duration::from_millis(5));
        }

        let closed = Instant::now();
        drop(client);
        serving.join().unwrap().unwrap();
        let took = closed.elapsed();
        assert!(took >= grace, "it did not wait at all: {took:?}");
        assert!(
            took < Duration::from_secs(5),
            "it waited for the call: {took:?}"
        );
        // Only the ping was answered. The command is not this server's to
        // end: it runs on in its sandbox.
        assert_eq!(output.messages().len(), 1);

        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
    }

    #[test]
    fn lines_are_read_whole_and_never_past_the_limit() {
        let mut input = Cursor::new(b"one\n\ntwo two\r\nlast".to_vec());
        let mut line = Vec::new();
        let mut read = |line: &mut Vec<u8>| read_line(&mut input, line, 8).unwrap();
        assert_eq!(
            (read(&mut line), line.as_slice()),
            (Line::Whole, &b"one\n"[..])
        );
        assert_eq!(
            (read(&mut line), line.as_slice()),
            (Line::Whole, &b"\n"[..])
        );
        assert_eq!(
            read(&mut line),
            Line::TooLong {
                head: b"two two\r\n".to_vec(),
                tail: b"two two\r\n".to_vec(),
            }
        );
        assert!(line.is_empty());
        assert_eq!(
            (read(&mut line), line.as_slice()),
            (Line::Whole, &b"last"[..])
        );
        assert_eq!(read(&mut line), Line::End);
        assert_eq!(read(&mut line), Line::End);

        // A line far longer than the reader's own buffer is thrown away
        // without being held, and the line after it is read as usual.
        let mut long = b"START".to_vec();
        long.extend(vec![b'x'; 300_000]);
        long.extend(b"END\nnext\n");
        let mut input = BufReader::with_capacity(64, Cursor::new(long));
        let Line::TooLong { head, tail } = read_line(&mut input, &mut line, 100).unwrap() else {
            panic!("the line fits in 100 bytes");
        };
        // Its two ends are kept, each of a fixed size, and nothing between.
        assert!(head.starts_with(b"START") && head.len() == EDGE_BYTES);
        assert!(tail.ends_with(b"xEND\n") && tail.len() == EDGE_BYTES);
        assert!(line.capacity() < 1000, "{}", line.capacity());
        assert_eq!(read_line(&mut input, &mut line, 100).unwrap(), Line::Whole);
        assert_eq!(line, b"next\n");
    }

    #[test]
    fn the_usage_is_short_and_says_how_the_server_is_started() {
        assert!(USAGE.lines().count() <= 12);
        assert!(USAGE.lines().all(|line| line.chars().count() <= 80));
        assert!(USAGE.contains("enclo setup"));
    }
}
