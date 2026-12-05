//! What carries a client's requests to a daemon: a Unix socket on this
//! machine, or `ssh` to another one.
//!
//! Over SSH a request runs the user's own `ssh` with `enclo dial-stdio` on
//! the host, which copies its standard input and output to the daemon's
//! socket there, so the bytes are the ones a local client sends. D25 has
//! the reasons. Every request is a new `ssh` process, and they share one
//! connection through OpenSSH's ControlMaster, kept for a minute after the
//! last, so only the first request pays for the login. Windows' OpenSSH
//! has no ControlMaster, so there each request logs in on its own.
//!
//! What it leaves out: any transport but these two. A TCP listener with
//! TLS arrives in milestone 3.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use enclo_sys::UnixStream;

/// Whether this machine's `ssh` can share a connection. Windows' OpenSSH
/// has no ControlMaster: asked for one, it fails to start.
const MULTIPLEXES: bool = cfg!(unix);

/// The command `ssh` runs on a deployed host. With a forced-command key
/// sshd runs its own and ignores this one.
pub const DIAL_COMMAND: &str = "enclo dial-stdio";

/// A daemon reached over SSH.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ssh {
    /// What `ssh` is given: `user@host`, or a name from `~/.ssh/config`.
    pub destination: String,
    pub port: Option<u16>,
    /// The identity to log in with, such as the key deploy made.
    pub key: Option<PathBuf>,
    /// Where the shared connection's control socket goes.
    pub control_dir: PathBuf,
    /// What runs on the host, `enclo dial-stdio` unless it is elsewhere.
    pub remote_command: String,
}

impl Ssh {
    /// The `ssh` command for one request.
    pub fn command(&self) -> Command {
        self.command_with(MULTIPLEXES)
    }

    /// The `ssh` command, sharing one connection between requests when
    /// `multiplex` says this machine's `ssh` can.
    fn command_with(&self, multiplex: bool) -> Command {
        let mut command =
            Command::new(std::env::var_os("ENCLO_SSH").unwrap_or_else(|| "ssh".into()));
        command.args(["-T", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=15"]);
        if multiplex {
            command
                .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=60"])
                .arg("-o")
                .arg(format!("ControlPath={}/ssh-%C", self.control_dir.display()));
        }
        if let Some(port) = self.port {
            command.arg("-p").arg(port.to_string());
        }
        if let Some(key) = &self.key {
            command
                .arg("-i")
                .arg(key)
                .args(["-o", "IdentitiesOnly=yes"]);
        }
        command
            .arg("--")
            .arg(&self.destination)
            .arg(&self.remote_command);
        command
    }
}

/// Where a daemon listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// A socket on this machine: its directory and its name in it.
    Unix {
        dir: PathBuf,
        name: String,
    },
    Ssh(Ssh),
}

impl Endpoint {
    /// For a message: the socket's path, or `ssh` and the destination.
    pub fn describe(&self) -> String {
        match self {
            Endpoint::Unix { dir, name } => dir.join(name).display().to_string(),
            Endpoint::Ssh(ssh) => format!("ssh {}", ssh.destination),
        }
    }
}

/// One connection to a daemon.
pub struct Conn {
    inner: Inner,
}

enum Inner {
    Unix(UnixStream),
    Ssh {
        child: Child,
        stdin: Option<ChildStdin>,
        stdout: ChildStdout,
        /// What `ssh` said on its standard error, for an error message.
        said: Arc<Mutex<Vec<u8>>>,
    },
}

impl Conn {
    pub fn unix(stream: UnixStream, reply_timeout: Duration) -> io::Result<Conn> {
        stream.set_read_timeout(Some(reply_timeout))?;
        Ok(Conn {
            inner: Inner::Unix(stream),
        })
    }

    /// Starts `ssh` for one request.
    pub fn ssh(target: &Ssh) -> Result<Conn> {
        if MULTIPLEXES {
            std::fs::create_dir_all(&target.control_dir).ok();
        }
        let mut child = target
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting ssh")?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout was piped");
        let said = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let said = Arc::clone(&said);
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut said = said.lock().unwrap_or_else(|p| p.into_inner());
                    // The end of it is what explains a failure.
                    said.extend_from_slice(&buf[..n]);
                    let len = said.len();
                    if len > 8192 {
                        said.drain(..len - 8192);
                    }
                }
            });
        }
        Ok(Conn {
            inner: Inner::Ssh {
                child,
                stdin,
                stdout,
                said,
            },
        })
    }

    /// Ends the sending side: the daemon sees the end of the request
    /// stream, and the reply can still be read.
    pub fn shutdown_write(&mut self) {
        match &mut self.inner {
            Inner::Unix(stream) => {
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
            Inner::Ssh { stdin, .. } => {
                stdin.take();
            }
        }
    }

    /// What `ssh` says on its standard error, to read once a reply did
    /// not come. `None` for a Unix socket.
    pub fn said(&self) -> Option<Said> {
        match &self.inner {
            Inner::Unix(_) => None,
            Inner::Ssh { said, .. } => Some(Said(Arc::clone(said))),
        }
    }
}

/// The standard error of one `ssh`.
pub struct Said(Arc<Mutex<Vec<u8>>>);

impl Said {
    /// Its last lines, if it said anything.
    pub fn text(&self) -> Option<String> {
        // Give the reader thread a moment to catch the last line.
        thread::sleep(Duration::from_millis(100));
        let said = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let text = String::from_utf8_lossy(&said).trim().to_owned();
        (!text.is_empty()).then_some(text)
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.inner {
            Inner::Unix(stream) => stream.read(buf),
            Inner::Ssh { stdout, .. } => stdout.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.inner {
            Inner::Unix(stream) => stream.write(buf),
            Inner::Ssh { stdin, .. } => match stdin {
                Some(stdin) => stdin.write(buf),
                None => Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "the request was ended",
                )),
            },
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            Inner::Unix(stream) => stream.flush(),
            Inner::Ssh { stdin, .. } => stdin.as_mut().map_or(Ok(()), |s| s.flush()),
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Inner::Ssh { child, stdin, .. } = &mut self.inner {
            stdin.take();
            // dial-stdio ends when the daemon closes the connection, which
            // it has once the reply was read. One that lingers is ended.
            for _ in 0..20 {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Copies standard input to `stream` and `stream` to standard output, until
/// both directions end: `enclo dial-stdio`, on a deployed host.
pub fn pump(stream: UnixStream) -> io::Result<()> {
    let mut to_daemon = stream.try_clone()?;
    let mut from_daemon = stream;
    let upload = thread::spawn(move || -> io::Result<()> {
        let mut stdin = io::stdin().lock();
        io::copy(&mut stdin, &mut to_daemon)?;
        let _ = to_daemon.shutdown(std::net::Shutdown::Write);
        Ok(())
    });
    let mut stdout = io::stdout().lock();
    io::copy(&mut from_daemon, &mut stdout)?;
    stdout.flush()?;
    // The reply is over. Whatever the client still sends is not read.
    drop(upload);
    Ok(())
}

/// The directory for `ssh`'s control sockets under a home.
pub fn control_dir(home: &Path) -> PathBuf {
    home.join("run").join("ssh")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ssh_command_shares_a_connection_and_uses_the_key() {
        let ssh = Ssh {
            destination: "deploy@host".into(),
            port: Some(2222),
            key: Some("/k/id".into()),
            control_dir: "/h/run/ssh".into(),
            remote_command: DIAL_COMMAND.into(),
        };
        let command = ssh.command_with(true);
        let args: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let joined = args.join(" ");
        assert!(joined.contains("BatchMode=yes"), "{joined}");
        assert!(joined.contains("ControlPath=/h/run/ssh/ssh-%C"), "{joined}");
        assert!(joined.contains("-p 2222"), "{joined}");
        assert!(
            joined.contains("-i /k/id -o IdentitiesOnly=yes"),
            "{joined}"
        );
        assert!(
            joined.ends_with("-- deploy@host enclo dial-stdio"),
            "{joined}"
        );
    }

    #[test]
    fn without_controlmaster_each_request_logs_in_alone() {
        let ssh = Ssh {
            destination: "deploy@host".into(),
            port: None,
            key: None,
            control_dir: "/h/run/ssh".into(),
            remote_command: DIAL_COMMAND.into(),
        };
        let joined: Vec<String> = ssh
            .command_with(false)
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let joined = joined.join(" ");
        assert!(!joined.contains("Control"), "{joined}");
        assert!(joined.contains("BatchMode=yes"), "{joined}");
        assert!(
            joined.ends_with("-- deploy@host enclo dial-stdio"),
            "{joined}"
        );
    }
}
