//! Finding the daemon, and starting it when nothing answers.
//!
//! The local context's daemon listens on `run/enclod.sock` in the home.
//! [`local`] returns a client for it that is known to answer:
//!
//! 1. It asks `GET /v1/node`. A daemon that answers with this client's
//!    version, or a newer one, is used as it is.
//! 2. A daemon that answers with an older version is asked to exit with
//!    `POST /v1/node/exit`, and is then treated as absent. The one started
//!    next is this client's own version and adopts the running sandboxes.
//! 3. When nothing answers, the client takes `run/enclod.lock`, asks again
//!    in case another client started one meanwhile, and otherwise starts
//!    `<program> daemon --home <home>` in a session of its own, with its
//!    output appended
//!    to `log/enclod.log`, and waits for it to answer. Two clients that race
//!    get one daemon.
//!
//! The daemon is started without `ENCLO_CPUS`, `ENCLO_MEMORY_MIB` and
//! `ENCLO_IDLE_TIMEOUT_SECS`. They are a client's settings, and a client
//! sends them in its requests, so the daemon started by one client does
//! not apply them to every other.
//!
//! [`resolve`] is what a command calls. It reads the context: a deployed
//! host is reached over SSH, and `local` is this machine, where a host that
//! `enclo deploy` installed has a system daemon on [`SYSTEM_SOCKET`], which
//! is used and never joined by a per-user one. A client never falls back
//! from one daemon to another.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

use crate::client::Client;
use crate::error::{Code, coded};

/// The daemon's socket, in the run directory.
pub const SOCKET: &str = "enclod.sock";
/// The lock a client holds while it starts a daemon.
pub const START_LOCK: &str = "enclod.lock";
/// The daemon's log, in the log directory.
pub const LOG: &str = "enclod.log";
/// How long a started daemon has to answer.
pub const START_WAIT: Duration = Duration::from_secs(20);
/// How long an older daemon has to go after it was asked to.
const EXIT_WAIT: Duration = Duration::from_secs(15);
/// The variables a client keeps to itself. See the top of the file.
pub const CLIENT_VARS: [&str; 3] = ["ENCLO_CPUS", "ENCLO_MEMORY_MIB", "ENCLO_IDLE_TIMEOUT_SECS"];

/// Where the local daemon of a home has its socket.
pub fn run_dir(home: &Path) -> PathBuf {
    home.join("run")
}

pub fn log_dir(home: &Path) -> PathBuf {
    home.join("log")
}

/// The client's own version.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Where the system daemon of a deployed host listens. `ENCLO_SYSTEM_SOCKET`
/// moves it, for tests.
pub const SYSTEM_SOCKET: &str = "/run/enclo/enclod.sock";

pub fn system_socket() -> PathBuf {
    std::env::var_os("ENCLO_SYSTEM_SOCKET")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from(SYSTEM_SOCKET), PathBuf::from)
}

/// A client of the daemon the context of this command names, with the
/// context's name: `local`, or a deployed host over SSH. `asked` is a
/// `--context` from the command line.
pub fn resolve(home: &Path, program: &Path, asked: Option<&str>) -> Result<(Client, String)> {
    let resolved = crate::context::Contexts::load(home)?.resolve(asked)?;
    let client = match &resolved.remote {
        None => this_machine(home, program)?,
        Some(remote) => Client::ssh(crate::transport::Ssh {
            destination: remote.ssh.clone(),
            port: remote.port,
            key: remote.key.clone(),
            control_dir: crate::transport::control_dir(home),
            remote_command: remote
                .remote_command
                .clone()
                .unwrap_or_else(|| crate::transport::DIAL_COMMAND.to_owned()),
        }),
    };
    Ok((client, resolved.name))
}

/// This machine's daemon: the system one when this host has one, else the
/// user's own, started when it is not running. Never a user's own beside a
/// system one: that would be a second set of sandboxes nobody asked for.
pub fn this_machine(home: &Path, program: &Path) -> Result<Client> {
    match system_daemon(&system_socket())? {
        Some(client) => Ok(client),
        None => local(home, program),
    }
}

/// The system daemon at `system`, `None` when this host has none, or why
/// it cannot be used.
pub fn system_daemon(system: &Path) -> Result<Option<Client>> {
    let dir = system.parent().unwrap_or(Path::new("/"));
    // The socket's directory is the `enclo` group's alone, so someone
    // outside the group cannot even see whether the socket is there. The
    // directory being there is enough to know this host has a system
    // daemon, and that this user must not get one of their own.
    match fs::symlink_metadata(system) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return Err(not_in_group(system));
        }
        Err(_) if fs::symlink_metadata(dir).is_ok() && dir != Path::new("/") => {
            return Err(crate::error::coded_retry(
                Code::Unavailable,
                format!(
                    "this host's enclo daemon is not running: {} is not there. \
                     `systemctl status enclod` says why",
                    system.display()
                ),
            ));
        }
        Err(_) => return Ok(None),
    }
    let name = system
        .file_name()
        .map_or_else(|| SOCKET.into(), |n| n.to_string_lossy().into_owned());
    match crate::unix::connect(dir, &name, Duration::from_secs(5)) {
        Ok(Some(_)) => Ok(Some(Client::at(dir, &name))),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(not_in_group(system)),
        Ok(None) | Err(_) => Err(crate::error::coded_retry(
            Code::Unavailable,
            format!(
                "this host's enclo daemon is not answering on {}. `systemctl status enclod` \
                 says why",
                system.display()
            ),
        )),
    }
}

/// What someone outside the `enclo` group of a deployed host is told.
fn not_in_group(system: &Path) -> anyhow::Error {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "<user>".to_owned());
    coded(
        Code::PolicyDenied,
        format!(
            "this host's enclo daemon listens on {}, and {user} may not use it. Add {user} to \
             the enclo group, with `enclo deploy --grant {user}` from the machine that deployed \
             or `sudo usermod -aG enclo {user}` here, and log in again",
            system.display()
        ),
    )
}

/// A client of the local daemon of `home`, started from `program` when it is
/// not running. `program` is the `enclo` binary.
pub fn local(home: &Path, program: &Path) -> Result<Client> {
    let client = Client::at(&run_dir(home), SOCKET);
    if answers(&client)? {
        return Ok(client);
    }
    make_dirs(home)?;
    let lock = lock_start(&run_dir(home))?;
    // Another client may have started one while this waited for the lock.
    if answers(&client)? {
        return Ok(client);
    }
    start(home, program, &client)?;
    drop(lock);
    Ok(client)
}

/// A client of the local daemon of `home` if one answers, without starting
/// one. For `enclo status`, which reports and changes nothing.
pub fn running(home: &Path) -> Result<Option<Client>> {
    let client = Client::at(&run_dir(home), SOCKET);
    if client.open()?.is_none() {
        return Ok(None);
    }
    client.node()?;
    Ok(Some(client))
}

/// Whether a daemon of this version or a newer one answers. An older one is
/// asked to exit first, and then this is false.
fn answers(client: &Client) -> Result<bool> {
    // A daemon that was just killed can still take a connection for a
    // moment as it dies, and then drop it. That is a daemon that is gone,
    // and a few looks tell it from one that is there.
    let mut looks = 0;
    let node = loop {
        if client.open()?.is_none() {
            return Ok(false);
        }
        match client.node() {
            Ok(node) => break node,
            Err(err) if is_transport(&err) && looks < 20 => {
                looks += 1;
                thread::sleep(Duration::from_millis(50));
            }
            Err(err) if is_transport(&err) => return Ok(false),
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "a process listens on {} and does not answer as the enclo daemon",
                        client.socket().display()
                    )
                });
            }
        }
    };
    if !is_older(&node.version, version()) {
        return Ok(true);
    }
    eprintln!(
        "enclo: the daemon is version {}, older than this enclo's {}. Starting this one, which \
         adopts the running sandboxes",
        node.version,
        version()
    );
    client.exit()?;
    let deadline = Instant::now() + EXIT_WAIT;
    while client.open()?.is_some() {
        if Instant::now() >= deadline {
            return Err(coded(
                Code::Unavailable,
                format!(
                    "the daemon of version {} was asked to exit and is still there",
                    node.version
                ),
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(false)
}

/// Whether an error is the connection failing, and not an answer.
fn is_transport(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<io::Error>().is_some())
}

/// Whether version `a` is older than `b`, comparing numbers. A version that
/// does not parse is not older.
pub fn is_older(a: &str, b: &str) -> bool {
    match (numbers(a), numbers(b)) {
        (Some(a), Some(b)) => a < b,
        _ => false,
    }
}

fn numbers(version: &str) -> Option<Vec<u64>> {
    let core = version.split(['-', '+']).next()?;
    core.split('.').map(|part| part.parse().ok()).collect()
}

fn make_dirs(home: &Path) -> Result<()> {
    for dir in [home.to_owned(), run_dir(home), log_dir(home)] {
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
        }
    }
    Ok(())
}

/// Takes the start lock, waiting for another client that holds it to
/// finish its start.
fn lock_start(run: &Path) -> Result<File> {
    let path = run.join(START_LOCK);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let deadline = Instant::now() + START_WAIT + Duration::from_secs(5);
    loop {
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(err).with_context(|| format!("locking {}", path.display()));
        }
        if Instant::now() >= deadline {
            return Err(coded(
                Code::Unavailable,
                format!(
                    "another enclo has held {} for too long while starting the daemon",
                    path.display()
                ),
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Starts the daemon and waits until it answers.
fn start(home: &Path, program: &Path, client: &Client) -> Result<()> {
    let log_path = log_dir(home).join(LOG);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    let mut command = Command::new(program);
    // The home is on the command line, so `ps` says whose daemon it is.
    command
        .arg("daemon")
        .arg("--home")
        .arg(home)
        .env("ENCLO_HOME", home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    for var in CLIENT_VARS {
        command.env_remove(var);
    }
    // SAFETY: setsid is async-signal-safe and touches no memory. A daemon in
    // a session of its own gets no signal meant for the client's terminal.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {} daemon", program.display()))?;
    let deadline = Instant::now() + START_WAIT;
    let outcome = loop {
        if client.open()?.is_some() && client.node().is_ok() {
            break Ok(());
        }
        if let Some(status) = child.try_wait()? {
            break Err(anyhow!(
                "the enclo daemon exited at start, {status}. The end of {}:\n{}",
                log_path.display(),
                tail(&log_path)
            ));
        }
        if Instant::now() >= deadline {
            break Err(coded(
                Code::Unavailable,
                format!(
                    "the enclo daemon did not answer within {}s. See {}",
                    START_WAIT.as_secs(),
                    log_path.display()
                ),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    };
    // Reaped when it exits, so a client that lives long, such as the MCP
    // server, keeps no zombie.
    thread::spawn(move || {
        let _ = child.wait();
    });
    outcome
}

/// The last lines of a log, for an error.
fn tail(path: &Path) -> String {
    let text = fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&text[text.len().saturating_sub(2000)..]).into_owned();
    text.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number() {
        assert!(is_older("0.2.0", "0.3.0"));
        assert!(is_older("0.9.0", "0.10.0"));
        assert!(is_older("1.2.3", "1.2.4-dev"));
        assert!(!is_older("0.3.0", "0.3.0"));
        assert!(!is_older("0.4.0", "0.3.9"));
        assert!(!is_older("garbage", "0.3.0"));
    }
}

#[cfg(test)]
mod system_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_system_daemon_this_user_cannot_see_is_never_replaced_by_their_own() {
        let root = std::env::temp_dir().join(format!("enclo-system-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // No directory: no system daemon, so the user's own is used.
        let absent = root.join("absent").join("enclod.sock");
        assert!(system_daemon(&absent).unwrap().is_none());
        // The directory with no socket: the system daemon is down.
        let down = root.join("down");
        fs::create_dir_all(&down).unwrap();
        let err = system_daemon(&down.join("enclod.sock")).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::Unavailable, "{err:#}");
        // A directory this user may not enter: someone else's daemon.
        let closed = root.join("closed");
        fs::create_dir_all(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        let seen = system_daemon(&closed.join("enclod.sock"));
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
        // Root walks into any directory, and then finds no socket.
        // SAFETY: getuid cannot fail.
        if unsafe { libc::getuid() } != 0 {
            let err = seen.unwrap_err();
            assert_eq!(crate::error::code_of(&err), Code::PolicyDenied, "{err:#}");
            assert!(format!("{err:#}").contains("enclo group"), "{err:#}");
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
