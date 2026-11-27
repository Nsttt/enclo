//! Runs one command inside the workload root and relays its output.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Instant;

use enclo_proto::{Body, ExecExit, ExecOutput, ExecStart, Frame, MAX_OUTPUT_CHUNK, write_frame};

const DEFAULT_PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Exit codes a shell would use when it cannot start a command.
const EXIT_CANNOT_EXECUTE: i32 = 126;
const EXIT_NOT_FOUND: i32 = 127;

pub type Writer = Mutex<File>;

fn send(writer: &Writer, frame: &Frame) -> io::Result<()> {
    let mut guard = writer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    write_frame(&mut *guard, frame)
}

/// Copies one pipe to the shim until the process closes it.
fn pump(writer: &Writer, stream: u32, fd: u32, mut source: impl Read) -> io::Result<()> {
    let mut buf = vec![0u8; MAX_OUTPUT_CHUNK];
    loop {
        let n = match source.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let frame = Frame::on(
            stream,
            Body::ExecOutput(ExecOutput {
                fd,
                data: buf[..n].to_vec(),
            }),
        );
        send(writer, &frame)?;
    }
}

fn exit(writer: &Writer, stream: u32, code: i32, signal: i32, started: Instant) -> io::Result<()> {
    let frame = Frame::on(
        stream,
        Body::ExecExit(ExecExit {
            code,
            signal,
            duration_ns: started.elapsed().as_nanos() as u64,
        }),
    );
    send(writer, &frame)
}

/// Runs `start` chrooted into `root` and reports on `stream`. An error from
/// this function means the connection to the shim is broken. A command that
/// fails to start is reported to the shim, not returned: status 127 when the
/// program is not there, and 126 when it cannot be executed or its working
/// directory cannot be entered, each with a line on stderr that says which.
pub fn run(writer: &Writer, stream: u32, start: ExecStart, root: &str) -> io::Result<()> {
    let started = Instant::now();
    let Some((program, args)) = start.argv.split_first() else {
        let note = b"enclo-agent: exec with an empty argv\n".to_vec();
        send(
            writer,
            &Frame::on(stream, Body::ExecOutput(ExecOutput { fd: 2, data: note })),
        )?;
        return exit(writer, stream, EXIT_CANNOT_EXECUTE, 0, started);
    };

    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut has_path = false;
    for entry in &start.env {
        if let Some((key, value)) = entry.split_once('=') {
            has_path |= key == "PATH";
            command.env(key, value);
        }
    }
    if !has_path {
        let (key, value) = DEFAULT_PATH.split_once('=').expect("constant has '='");
        command.env(key, value);
    }

    let root = root.to_owned();
    let cwd = if start.cwd.is_empty() {
        "/".to_owned()
    } else {
        start.cwd.clone()
    };
    // Built before the fork, so the child has nothing to allocate.
    let cannot_enter = format!("enclo-agent: cannot enter {cwd}: ").into_bytes();
    // SAFETY: the closure runs in the forked child before exec. It calls
    // chroot and chdir, and when the directory cannot be entered, write and
    // _exit, which are async-signal-safe. The agent runs one exec at a time
    // and has no other threads when it forks, so nothing in the child can be
    // mid-allocation.
    unsafe {
        command.pre_exec(move || {
            std::os::unix::fs::chroot(&root)?;
            let Err(err) = std::env::set_current_dir(&cwd) else {
                return Ok(());
            };
            // An error returned from here reaches the parent as a failure to
            // start the program, and would be reported as "cannot run sh",
            // which sends the reader looking for a missing shell. So the
            // child says what is really wrong and exits itself. Descriptor 2
            // is already the command's stderr at this point.
            let reason: &[u8] = match err.raw_os_error() {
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

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let code = if e.kind() == io::ErrorKind::NotFound {
                EXIT_NOT_FOUND
            } else {
                EXIT_CANNOT_EXECUTE
            };
            let note = format!("enclo-agent: cannot run {program}: {e}\n").into_bytes();
            send(
                writer,
                &Frame::on(stream, Body::ExecOutput(ExecOutput { fd: 2, data: note })),
            )?;
            return exit(writer, stream, code, 0, started);
        }
    };

    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let (out, err) = std::thread::scope(|scope| {
        let out = scope.spawn(|| pump(writer, stream, 1, stdout));
        let err = scope.spawn(|| pump(writer, stream, 2, stderr));
        (out.join(), err.join())
    });

    let status = child.wait()?;
    for result in [out, err] {
        result.unwrap_or_else(|_| Err(io::Error::other("output thread panicked")))?;
    }

    let signal = status.signal().unwrap_or(0);
    let code = status.code().unwrap_or(128 + signal);
    exit(writer, stream, code, signal, started)
}
