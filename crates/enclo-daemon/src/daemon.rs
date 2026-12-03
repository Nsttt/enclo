//! `enclo daemon`: the per-user daemon, from start to exit.
//!
//! A client starts it when nothing answers on `run/enclod.sock`, in a
//! session of its own with its output in `log/enclod.log`. Then:
//!
//! 1. It takes `run/enclod.pid` with `flock` for its whole life, so two
//!    daemons never share a home and its `state.db`. One that finds the
//!    lock held exits at once.
//! 2. It removes a socket nobody answers on, left by a daemon that crashed,
//!    and binds its own with mode 0600. A path too long for `sockaddr_un`
//!    is bound from inside `run/`.
//! 3. It opens `state.db`, and the reconciler adopts what runs: see
//!    `service/reconcile.rs`.
//! 4. It serves `/v1` and accepts a connection only from a peer whose user
//!    id is its own. Everyone it lets in is an administrator of every
//!    sandbox of this home.
//! 5. Every few seconds the reconciler runs again. The daemon exits when it
//!    was asked to, on SIGTERM or SIGINT, when its socket is gone or is no
//!    longer the one it bound, and when it is idle: no request for the idle
//!    period, `ENCLO_DAEMON_IDLE_EXIT_SECS`, ten minutes by default, and no
//!    sandbox that is up or changing state.
//!
//! Sandboxes outlive it. Exiting stops none of them, and the next daemon
//! adopts them.
//!
//! The system daemon of a deployed host is the same, run by systemd as the
//! `enclo` user with `--system`: its socket is `/run/enclo/enclod.sock`,
//! mode 0660 for the `enclo` group, which is who may use it, so it lets in
//! any peer that can open it; it never exits when idle; and a client cannot
//! ask it to exit. `enclo deploy` installs it. D26 and 05-control-plane-api
//! have the reasons.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use enclo_api::connect::{self, SOCKET};
use enclo_sys::fs::OpenOptionsExt;

use crate::home::Home;
use crate::server;
use crate::service::{Daemon, VERSION, reconcile};

/// The lock the daemon holds for its life, with its pid in it.
pub const PID_FILE: &str = "enclod.pid";
/// How often the reconciler runs.
const TICK: Duration = Duration::from_secs(5);

/// Runs the daemon of `home` until it exits. With `system`, the socket at
/// that path, for the group of the daemon's user.
pub fn run(home: Home, system: Option<PathBuf>) -> Result<()> {
    home.ensure()?;
    let (run_dir, name) = match &system {
        None => (connect::run_dir(home.root()), SOCKET.to_owned()),
        Some(socket) => (
            socket
                .parent()
                .map_or_else(|| PathBuf::from("/"), Path::to_path_buf),
            socket
                .file_name()
                .map_or_else(|| SOCKET.to_owned(), |n| n.to_string_lossy().into_owned()),
        ),
    };
    if system.is_none() {
        crate::files::ensure_private_dir(&run_dir)
            .with_context(|| format!("creating {}", run_dir.display()))?;
    } else {
        // systemd's RuntimeDirectory, or whoever runs it by hand, made it.
        fs::create_dir_all(&run_dir).with_context(|| format!("creating {}", run_dir.display()))?;
    }
    let pid = match take_pid_lock(&run_dir)? {
        Some(lock) => lock,
        None => bail!(
            "another enclo daemon holds {}",
            run_dir.join(PID_FILE).display()
        ),
    };
    let socket = run_dir.join(&name);
    clear_stale(&run_dir, &name, &socket)?;
    let listener = enclo_api::unix::bind(&run_dir, &name)
        .with_context(|| format!("binding {}", socket.display()))?;
    if system.is_some() {
        enclo_sys::fs::set_mode(&socket, 0o660)
            .with_context(|| format!("opening {} to its group", socket.display()))?;
    }
    let bound = inode(&socket).context("reading the socket it bound")?;

    let mut daemon = Daemon::open(home)?;
    daemon.system = system.is_some();
    let daemon = Arc::new(daemon);
    eprintln!(
        "enclod: version {VERSION}, pid {}, serving {}",
        std::process::id(),
        socket.display()
    );
    match reconcile::pass(&daemon) {
        Ok(found) => eprintln!("enclod: {} sandboxes at start", found.sandboxes),
        Err(err) => eprintln!("enclod: reconciling at start: {err:#}"),
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("enclod")
        .build()
        .context("starting the runtime")?;
    let outcome = runtime.block_on(serve(daemon.clone(), listener, socket.clone(), bound, pid));
    // Removed only while it is still this daemon's: a newer one may have
    // bound its own in its place.
    if inode(&socket) == Some(bound) {
        let _ = fs::remove_file(&socket);
    }
    runtime.shutdown_timeout(Duration::from_secs(5));
    eprintln!("enclod: exited");
    outcome
}

/// Takes the pid lock, or `None` when another daemon holds it.
fn take_pid_lock(run_dir: &Path) -> Result<Option<fs::File>> {
    let path = run_dir.join(PID_FILE);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(fs::TryLockError::Error(err)) => {
            return Err(err).with_context(|| format!("locking {}", path.display()));
        }
    }
    file.set_len(0)?;
    writeln!(file, "{}", std::process::id())?;
    Ok(Some(file))
}

/// Removes a socket nobody answers on. One that answers belongs to a
/// daemon this one must not replace.
fn clear_stale(run_dir: &Path, name: &str, socket: &Path) -> Result<()> {
    if fs::symlink_metadata(socket).is_err() {
        return Ok(());
    }
    if enclo_api::unix::connect(run_dir, name, Duration::from_secs(1))?.is_some() {
        bail!("a daemon already answers on {}", socket.display());
    }
    fs::remove_file(socket).with_context(|| format!("removing the stale {}", socket.display()))
}

/// What tells one socket file from another put in its place: its device
/// and inode, and on Windows, where std names no file index, the moment it
/// was made.
#[cfg(unix)]
fn inode(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(windows)]
fn inode(path: &Path) -> Option<(u64, u64)> {
    let made = fs::symlink_metadata(path).ok()?.created().ok()?;
    let since = made.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some((since.as_secs(), u64::from(since.subsec_nanos())))
}

/// A Unix listener that lets in only this user, or, for the system daemon,
/// anyone the socket's mode lets open it.
#[cfg(unix)]
pub(crate) struct PeerChecked {
    inner: tokio::net::UnixListener,
    uid: Option<u32>,
}

#[cfg(unix)]
impl axum::serve::Listener for PeerChecked {
    type Io = tokio::net::UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => match stream.peer_cred() {
                    Ok(cred) if self.uid.is_none_or(|uid| cred.uid() == uid) => {
                        return (stream, addr);
                    }
                    Ok(cred) => eprintln!(
                        "enclod: refused a connection from user {}, not this daemon's",
                        cred.uid()
                    ),
                    // A client that only looked whether the daemon is there
                    // has hung up already, and there is nothing to refuse.
                    Err(e) if e.kind() == io::ErrorKind::NotConnected => {}
                    Err(e) => eprintln!("enclod: refused a connection whose peer is unknown: {e}"),
                },
                Err(e) => {
                    eprintln!("enclod: accepting: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// The daemon's socket on Windows, where tokio has no AF_UNIX listener.
///
/// A thread accepts with uds_windows and checks each peer's user, and each
/// connection goes to tokio as a `TcpStream` over the same socket. tokio's
/// reactor on Windows waits on any socket the same way, through the AFD
/// driver, and hyper only reads and writes it, so nothing TCP-specific is
/// ever asked of it.
#[cfg(windows)]
pub(crate) struct PeerChecked {
    accepted: tokio::sync::mpsc::Receiver<std::net::TcpStream>,
}

#[cfg(windows)]
impl PeerChecked {
    fn start(listener: enclo_sys::UnixListener, system: bool) -> io::Result<PeerChecked> {
        use std::os::windows::io::{FromRawSocket, IntoRawSocket};
        listener.set_nonblocking(false)?;
        let ours = enclo_sys::user::current()?;
        let (send, accepted) = tokio::sync::mpsc::channel(64);
        std::thread::Builder::new()
            .name("accept".to_owned())
            .spawn(move || {
                loop {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e) => {
                            eprintln!("enclod: accepting: {e}");
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                    };
                    match enclo_sys::user::peer(&stream) {
                        Ok(user) if system || user == ours => {}
                        Ok(_) => {
                            eprintln!("enclod: refused a connection from another user");
                            continue;
                        }
                        Err(e) => {
                            eprintln!("enclod: refused a connection whose peer is unknown: {e}");
                            continue;
                        }
                    }
                    // SAFETY: the socket is open and this is its one owner
                    // from here on.
                    let stream =
                        unsafe { std::net::TcpStream::from_raw_socket(stream.into_raw_socket()) };
                    if stream.set_nonblocking(true).is_err() || send.blocking_send(stream).is_err()
                    {
                        return;
                    }
                }
            })?;
        Ok(PeerChecked { accepted })
    }
}

#[cfg(windows)]
impl axum::serve::Listener for PeerChecked {
    type Io = tokio::net::TcpStream;
    type Addr = ();

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let Some(stream) = self.accepted.recv().await else {
                std::future::pending::<()>().await;
                unreachable!();
            };
            match tokio::net::TcpStream::from_std(stream) {
                Ok(stream) => return (stream, ()),
                Err(e) => eprintln!("enclod: taking a connection: {e}"),
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(())
    }
}

/// The daemon's listener for axum, letting in only this user, or anyone
/// who can open the socket for `system`. Called in the runtime.
pub(crate) fn listen(listener: enclo_sys::UnixListener, system: bool) -> io::Result<PeerChecked> {
    #[cfg(unix)]
    {
        listener.set_nonblocking(true)?;
        Ok(PeerChecked {
            inner: tokio::net::UnixListener::from_std(listener)?,
            // SAFETY: getuid cannot fail.
            uid: (!system).then(|| unsafe { libc::getuid() }),
        })
    }
    #[cfg(windows)]
    {
        PeerChecked::start(listener, system)
    }
}

/// How long requests under way may take once the daemon is exiting.
const DRAIN: Duration = Duration::from_secs(65);

async fn serve(
    daemon: Arc<Daemon>,
    listener: enclo_sys::UnixListener,
    socket: PathBuf,
    bound: (u64, u64),
    pid: fs::File,
) -> Result<()> {
    let listener = listen(listener, daemon.system)?;
    let watcher = daemon.clone();
    let watched = socket.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TICK);
        tick.tick().await;
        loop {
            tick.tick().await;
            let d = watcher.clone();
            let found = tokio::task::spawn_blocking(move || reconcile::pass(&d)).await;
            match found {
                Ok(Ok(found)) if !found.busy && watcher.quiet() => {
                    eprintln!("enclod: idle, so exiting");
                    watcher.exit();
                }
                Ok(Err(err)) => eprintln!("enclod: reconciling: {err:#}"),
                _ => {}
            }
            if !watcher.is_exiting() && inode(&watched) != Some(bound) {
                eprintln!(
                    "enclod: {} is gone or replaced, so exiting",
                    watched.display()
                );
                watcher.exit();
            }
        }
    });
    let stopper = daemon.clone();
    let stopped = Arc::new(tokio::sync::Notify::new());
    let notify = stopped.clone();
    let stop = async move {
        #[cfg(unix)]
        let (mut term, mut int) = (
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok(),
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok(),
        );
        // Windows has no SIGTERM. Ctrl+C and Ctrl+Break stand in for both
        // when the daemon runs in a console, and `enclo` asks it to exit
        // over the socket otherwise.
        #[cfg(windows)]
        let (mut term, mut int) = (
            tokio::signal::windows::ctrl_break().ok(),
            tokio::signal::windows::ctrl_c().ok(),
        );
        let mut look = tokio::time::interval(Duration::from_millis(100));
        loop {
            tokio::select! {
                _ = look.tick() => {}
                _ = async { match term.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending().await } } => {
                    eprintln!("enclod: {}", if cfg!(windows) { "Ctrl+Break" } else { "SIGTERM" });
                    break;
                }
                _ = async { match int.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending().await } } => {
                    eprintln!("enclod: {}", if cfg!(windows) { "Ctrl+C" } else { "SIGINT" });
                    break;
                }
            }
            if stopper.is_exiting() {
                break;
            }
        }
        // From here a client finds no daemon and starts one, which must be
        // able to bind and lock while this one finishes what is under way.
        stopper.exit();
        if inode(&socket) == Some(bound) {
            let _ = fs::remove_file(&socket);
        }
        drop(pid);
        notify.notify_one();
    };
    let serving = axum::serve(listener, server::router(daemon)).with_graceful_shutdown(stop);
    tokio::select! {
        served = serving => served.context("serving"),
        () = async {
            stopped.notified().await;
            tokio::time::sleep(DRAIN).await;
        } => {
            eprintln!("enclod: requests still under way after {}s", DRAIN.as_secs());
            Ok(())
        }
    }
}
