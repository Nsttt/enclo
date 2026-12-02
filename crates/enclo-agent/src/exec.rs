//! Starts a command and hands it to the threads that serve it.
//!
//! [`spawn`] returns as soon as the process exists. From then on the command
//! has up to four threads of its own: one per output pipe, one that feeds
//! its stdin when it has one, and a finisher that waits for the reaper to
//! collect the first process and then ends the stream. The thread that reads
//! the connection never waits for any of them.
//!
//! Each command leads a session and a process group of its own, so a signal
//! for it reaches everything it started and nothing another command did.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::Instant;

use enclo_proto::{Body, ExecExit, ExecOutput, ExecStart, ExecWindow, Frame, STREAM_WINDOW};

use crate::flow::{self, Credit, Link, Output, Queue, Regrant};
use crate::guest::{self, ROOT_DIR};
use crate::sys;
use crate::table::{Entry, State, Table};
use crate::user::{self, Account};

const DEFAULT_PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Where the agent's own binary is, in the system image it booted from. A
/// helper is this binary started again.
const AGENT_PATH: &str = "/enclo-agent";

/// Exit codes a shell would use when it cannot start a command.
const EXIT_CANNOT_EXECUTE: i32 = 126;
const EXIT_NOT_FOUND: i32 = 127;

/// The threads of a command hold little on their stacks: the buffers are on
/// the heap. A small stack keeps a guest with many commands and little
/// memory from running out of address space to promise.
const THREAD_STACK: usize = 256 * 1024;

/// The connection to the shim, as every thread that writes to it sees it.
pub type Wire = Link<File>;

/// A command that could not be started: the status to report and the line
/// that says why.
struct Failed {
    code: i32,
    note: String,
}

impl Failed {
    fn cannot_execute(note: String) -> Failed {
        Failed {
            code: EXIT_CANNOT_EXECUTE,
            note,
        }
    }
}

fn exit_frame(stream: u32, code: i32, signal: i32, started: Instant) -> Frame {
    Frame::on(
        stream,
        Body::ExecExit(ExecExit {
            code,
            signal,
            duration_ns: started.elapsed().as_nanos() as u64,
        }),
    )
}

/// Starts `start` on `stream` and returns at once. Everything that happens
/// to the command afterwards is reported on its stream by its own threads.
///
/// A command that cannot be started is reported the same way and not
/// returned: one line on stderr that says why, then an exit with status 127
/// when the program is not there and 126 for everything else, as a shell
/// would give.
pub fn spawn(link: &Arc<Wire>, table: &Arc<Table>, stream: u32, start: ExecStart) {
    let started = Instant::now();
    let Err(failed) = launch(link, table, stream, start, started) else {
        return;
    };
    // The table's lock is free again here. The writer is never taken under
    // it, because a finisher takes the two the other way round.
    let note = format!("enclo-agent: {}\n", failed.note).into_bytes();
    link.send(&Frame::on(
        stream,
        Body::ExecOutput(ExecOutput { fd: 2, data: note }),
    ));
    link.send(&exit_frame(stream, failed.code, 0, started));
}

/// The account a command of the workload runs as. A helper has none: it
/// is the agent, and runs as root.
fn account_of(start: &ExecStart) -> Result<Option<Account>, Failed> {
    if !start.helper.is_empty() {
        return Ok(None);
    }
    user::resolve(Path::new(ROOT_DIR), &start.user)
        .map(Some)
        .map_err(|e| Failed::cannot_execute(format!("cannot choose who runs it: {e}")))
}

/// The environment of a command of the workload: the image's, then the
/// request's, which replaces a key the image set, then `PATH`, `HOME`,
/// `USER` and `LOGNAME` for whatever is still missing.
fn environment(start: &ExecStart, account: &Account) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    let mut set = |key: &str, value: &str| match env.iter_mut().find(|(k, _)| k == key) {
        Some(entry) => entry.1 = value.to_owned(),
        None => env.push((key.to_owned(), value.to_owned())),
    };
    for (key, value) in user::image_env(Path::new(ROOT_DIR)) {
        set(&key, &value);
    }
    for entry in &start.env {
        if let Some((key, value)) = entry.split_once('=') {
            set(key, value);
        }
    }
    let (_, path) = DEFAULT_PATH.split_once('=').expect("constant has '='");
    for (key, value) in [
        ("PATH", path),
        ("HOME", &account.home),
        ("USER", &account.name),
        ("LOGNAME", &account.name),
    ] {
        if !env.iter().any(|(k, _)| k == key) {
            env.push((key.to_owned(), value.to_owned()));
        }
    }
    env
}

/// The program and its arguments, environment and pipes, with nothing
/// started yet.
fn command(start: &ExecStart, account: Option<&Account>) -> Result<Command, Failed> {
    let mut command;
    if let Some(account) = account {
        let Some((program, args)) = start.argv.split_first() else {
            return Err(Failed::cannot_execute("exec with an empty argv".to_owned()));
        };
        command = Command::new(program);
        command
            .args(args)
            .env_clear()
            .envs(environment(start, account));
    } else {
        // A helper is the agent itself, run outside the workload root, so
        // it works whatever the workload did to its own programs. It gets
        // no environment: nothing the shim sends should steer it.
        command = Command::new(AGENT_PATH);
        command
            .arg("fs")
            .arg(&start.helper)
            .args(&start.argv)
            .env_clear();
    }
    command
        .stdin(if start.stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(command)
}

/// Makes the child lead a session of its own and, for a command of the
/// workload, enter the workload root, become its account and go to its
/// working directory, which is the account's home unless one is named.
fn confine(
    command: &mut Command,
    start: &ExecStart,
    account: Option<&Account>,
) -> Result<(), Failed> {
    let in_workload = account.is_some();
    let root_account = Account::root();
    let account = account.unwrap_or(&root_account);
    let cwd = if start.cwd.is_empty() {
        account.home.as_str()
    } else {
        &start.cwd
    };
    let ns = if in_workload {
        guest::workload_ns().map_err(|e| {
            Failed::cannot_execute(format!("cannot open the workload's namespace: {e}"))
        })?
    } else {
        None
    };
    let (uid, gid) = (account.uid, account.gid);
    let groups: Vec<libc::gid_t> = account.groups.clone();
    let switch = uid != 0 || gid != 0 || groups != [0];
    // Everything the child needs is built here, before the fork. The agent
    // has other threads, and one of them may hold the allocator's lock at
    // the moment of the fork. The child would wait for it for ever.
    let root = CString::new(ROOT_DIR).expect("constant has no NUL");
    let c_cwd = CString::new(cwd).map_err(|_| {
        Failed::cannot_execute("cannot enter a directory whose name holds a NUL byte".to_owned())
    })?;
    let cannot_enter = format!("enclo-agent: cannot enter {cwd}: ").into_bytes();
    // SAFETY: the closure runs in the forked child before exec, where only
    // async-signal-safe calls are allowed. It calls setsid, chroot,
    // setgroups, setgid, setuid, chdir, write and _exit, reads errno, and
    // touches only memory that was allocated before the fork. It allocates
    // nothing and takes no lock.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if !in_workload {
                // A helper enters the workload root by itself, once it has
                // opened what it needs from outside.
                return Ok(());
            }
            // The namespace is moved in here, so its descriptor stays open
            // until the command has started.
            let ns_fd = ns.as_ref().map(std::os::fd::AsRawFd::as_raw_fd);
            if !guest::enter_workload(ns_fd, &root) {
                return Err(io::Error::last_os_error());
            }
            // Groups and the group first: once the uid is not root, neither
            // can be changed.
            if switch
                && (libc::setgroups(groups.len(), groups.as_ptr()) != 0
                    || libc::setgid(gid) != 0
                    || libc::setuid(uid) != 0)
            {
                return Err(io::Error::last_os_error());
            }
            if libc::chdir(c_cwd.as_ptr()) == 0 {
                return Ok(());
            }
            // An error returned from here reaches the parent as a failure to
            // start the program, and would be reported as "cannot run sh",
            // which sends the reader looking for a missing shell. So the
            // child says what is really wrong and exits itself. Descriptor 2
            // is already the command's stderr at this point.
            let reason: &[u8] = match io::Error::last_os_error().raw_os_error() {
                Some(libc::ENOENT) => b"No such file or directory\n",
                Some(libc::ENOTDIR) => b"Not a directory\n",
                Some(libc::EACCES) => b"Permission denied\n",
                _ => b"the directory cannot be entered\n",
            };
            for part in [cannot_enter.as_slice(), reason] {
                libc::write(2, part.as_ptr().cast(), part.len());
            }
            libc::_exit(EXIT_CANNOT_EXECUTE)
        });
    }
    Ok(())
}

fn launch(
    link: &Arc<Wire>,
    table: &Arc<Table>,
    stream: u32,
    start: ExecStart,
    started: Instant,
) -> Result<(), Failed> {
    let refused = |refusal| {
        Failed::cannot_execute(format!(
            "cannot start a command on stream {stream}: {refusal}"
        ))
    };
    // Asked before any work is done, and again under the hold that inserts.
    table.lock().check(stream).map_err(refused)?;

    let account = account_of(&start)?;
    let mut command = command(&start, account.as_ref())?;
    confine(&mut command, &start, account.as_ref())?;
    let name = if start.helper.is_empty() {
        start.argv[0].clone()
    } else {
        format!("the {} helper", start.helper)
    };

    // Held from before the fork until the entry is in. The reaper takes
    // this lock before it collects anything, so however fast the child
    // exits, its status finds the entry.
    let mut slots = table.lock();
    slots.check(stream).map_err(refused)?;
    let mut child = command.spawn().map_err(|e| Failed {
        code: if e.kind() == io::ErrorKind::NotFound {
            EXIT_NOT_FOUND
        } else {
            EXIT_CANNOT_EXECUTE
        },
        note: format!("cannot run {name}: {e}"),
    })?;
    // setsid made the child the leader of a group with its own number.
    let pid = child.id() as i32;
    let (status, exited) = channel();
    let output = Arc::new(Output::new(stream, 2));
    let credit = (start.out_window > 0).then(|| Arc::new(Credit::new(start.out_window)));
    let stdin = start.stdin.then(|| Arc::new(Queue::new(STREAM_WINDOW)));
    let entry = Entry {
        pid,
        pgid: pid,
        state: State::Running,
        status,
        stdin: stdin.clone(),
        credit: credit.clone(),
    };
    slots.insert(stream, entry).map_err(refused)?;
    table.note_spawn(&mut slots);

    let threads = Threads {
        link,
        table,
        stream,
        started,
        output: &output,
        credit,
        stdin,
    };
    if let Err(e) = threads.start(&mut child, exited) {
        // A command nothing serves would run unseen and never end its
        // stream. End it here. Removing the entry also tells a finisher
        // that did start to stand down, and the reaper then collects the
        // process as it does an orphan.
        slots.remove(stream);
        let _ = sys::signal_group(pid, libc::SIGKILL);
        drop(slots);
        let exit = exit_frame(stream, EXIT_CANNOT_EXECUTE, 0, started);
        let note = format!("enclo-agent: cannot serve {name}: {e}\n").into_bytes();
        link.send_on(
            &output,
            &Frame::on(stream, Body::ExecOutput(ExecOutput { fd: 2, data: note })),
        );
        link.finish(&output, &exit, || {});
    }
    // The child is never waited for through this handle: the reaper
    // collects it, like every other process in the guest.
    Ok(())
}

/// What the threads of one command share.
struct Threads<'a> {
    link: &'a Arc<Wire>,
    table: &'a Arc<Table>,
    stream: u32,
    started: Instant,
    output: &'a Arc<Output>,
    credit: Option<Arc<Credit>>,
    stdin: Option<Arc<Queue>>,
}

impl Threads<'_> {
    fn thread(&self, role: &str) -> thread::Builder {
        thread::Builder::new()
            .name(format!("{role}-{}", self.stream))
            .stack_size(THREAD_STACK)
    }

    fn start(&self, child: &mut Child, exited: Receiver<i32>) -> io::Result<()> {
        // The finisher first: once it exists, the stream is sure to end.
        let (link, table, output) = (
            Arc::clone(self.link),
            Arc::clone(self.table),
            Arc::clone(self.output),
        );
        let (credit, stdin) = (self.credit.clone(), self.stdin.clone());
        let (stream, started) = (self.stream, self.started);
        self.thread("exit").spawn(move || {
            // The sender lives in the table's entry. If it goes without a
            // status, the command was given up at its start.
            let Ok(status) = exited.recv() else {
                return;
            };
            finish(
                &link,
                &table,
                &output,
                credit.as_deref(),
                stream,
                status,
                started,
            );
            // Nothing more goes to or comes from this stream.
            if let Some(stdin) = stdin {
                stdin.close();
            }
            if let Some(credit) = credit {
                credit.close();
            }
        })?;

        let stdout = child.stdout.take().expect("stdout was piped");
        let (link, output, credit) = (
            Arc::clone(self.link),
            Arc::clone(self.output),
            self.credit.clone(),
        );
        self.thread("out")
            .spawn(move || flow::pump(&link, &output, 1, stdout, credit.as_deref()))?;

        let stderr = child.stderr.take().expect("stderr was piped");
        let (link, output) = (Arc::clone(self.link), Arc::clone(self.output));
        self.thread("err")
            .spawn(move || flow::pump(&link, &output, 2, stderr, None))?;

        if let Some(queue) = self.stdin.clone() {
            let pipe = child.stdin.take().expect("stdin was piped");
            let (link, output) = (Arc::clone(self.link), Arc::clone(self.output));
            let stream = self.stream;
            self.thread("in")
                .spawn(move || feed(&link, &output, stream, &queue, pipe))?;
        }
        Ok(())
    }
}

/// Ends a command's stream once its first process is collected: waits for
/// the output to be complete or quiet, then sends the exit as the stream's
/// last frame and gives the stream's number back.
fn finish(
    link: &Wire,
    table: &Table,
    output: &Output,
    credit: Option<&Credit>,
    stream: u32,
    status: i32,
    started: Instant,
) {
    // Taken now, so the wait below does not count as the command's time.
    let ran_for = started.elapsed();
    output.settle(credit);
    let status = ExitStatus::from_raw(status);
    let signal = status.signal().unwrap_or(0);
    let exit = Frame::on(
        stream,
        Body::ExecExit(ExecExit {
            code: status.code().unwrap_or(128 + signal),
            signal,
            duration_ns: ran_for.as_nanos() as u64,
        }),
    );
    // The entry goes just before the frame, under the writer. A shim that
    // reads the exit and reuses the number at once finds it free, and a
    // shutdown that sees the table empty and then takes the writer for its
    // last word knows every exit went out first.
    link.finish(output, &exit, || {
        table.lock().remove(stream);
    });
}

/// Writes a command's stdin as the shim sends it, and grants the shim more
/// credit as the command reads.
fn feed(link: &Wire, output: &Output, stream: u32, queue: &Queue, pipe: impl Write) {
    let grant = |bytes: u64| {
        link.send_on(
            output,
            &Frame::on(stream, Body::ExecWindow(ExecWindow { bytes })),
        );
    };
    let mut pipe = Some(pipe);
    let mut regrant = Regrant::new(STREAM_WINDOW);
    grant(STREAM_WINDOW);
    while let Some(chunk) = queue.pop() {
        if let Some(open) = pipe.as_mut() {
            // A command that closed its stdin, or exited, takes no more.
            // The shim is not told: it keeps sending, the bytes are
            // dropped here, and the credit keeps flowing so that it never
            // waits on a command that stopped reading.
            if open.write_all(&chunk.data).is_err() {
                pipe = None;
            }
        }
        if chunk.eof {
            pipe = None;
        }
        if let Some(bytes) = regrant.consumed(chunk.data.len() as u64) {
            grant(bytes);
        }
    }
}
