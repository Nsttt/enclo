//! The supervisor's dealings with the system on Windows: starting the VM
//! process and watching it, Ctrl+C in place of the stop signals, and the
//! sandbox's lock.
//!
//! The sandbox's lock is two bytes of its lock file, since Windows cannot
//! hand an open file to a child the way Unix hands it a descriptor: this
//! process locks [`SUPERVISOR_BYTE`], and the VM process locks
//! [`crate::vm::VM_BYTE`] before it boots and holds it until it exits. A
//! lock of the whole file, which is what the daemon takes to see whether a
//! sandbox is in use, conflicts with either, so the disk is covered from
//! this process's start until the last of the two is gone.
//!
//! The VM process is watched through its process handle, a copy of which
//! this process keeps. A handle names its process for as long as it is
//! open, so ending the process by it can never reach another one, which on
//! Unix takes the care `collect` takes over process ids.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, FALSE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, TerminateProcess, WaitForSingleObject,
};

use super::{Exit, Launched, Lock, StopSignals, VmLauncher, VmNet};
use crate::session::Flag;
use crate::vm::SUPERVISOR_ENV;

/// What [`Vm::kill`] ends the VM process with, and so its exit code. The
/// number a process killed by SIGKILL is reported with on Unix.
const KILLED: u32 = 128 + 9;

/// The byte of the lock file this process locks.
const SUPERVISOR_BYTE: u32 = 0;

/// How long the lock may stay with whoever started this process. The
/// starter holds it while it prepares the boot and lets go once this
/// process runs.
const LOCK_PATIENCE: Duration = Duration::from_secs(5);

/// Starts the VM process. It is told this process's id, opens this process
/// by it, and checks that it is its parent. The network link and the lock
/// are not passed: the VMM dials the stack's socket by its name, and the
/// VM process locks a byte of the lock file of its own.
pub(super) fn launch(
    launcher: &VmLauncher,
    spec_path: &Path,
    origin: Option<&Path>,
    _net: Option<VmNet>,
    _lock: Option<enclo_sys::fs::RawFile>,
) -> Result<Launched> {
    let mut command = (launcher.build)(spec_path);
    if let Some(origin) = origin {
        command.current_dir(origin);
    }
    command.env(SUPERVISOR_ENV, std::process::id().to_string());
    let child = command.spawn().context("starting the VM process")?;
    Ok(Launched {
        child,
        lifeline: (),
    })
}

/// The VM process as the supervisor sees it: running, or ended with a
/// status.
pub(super) struct Vm {
    pub(super) pid: u32,
    process: Arc<OwnedHandle>,
    exit: Arc<Exit>,
}

impl Vm {
    /// Starts the thread that waits for the child. When the child ends it
    /// records the status, raises `gone` and runs `ended`.
    pub(super) fn watch(
        child: Child,
        gone: Arc<Flag>,
        ended: impl FnOnce() + Send + 'static,
    ) -> Result<Vm> {
        let pid = child.id();
        let process = Arc::new(duplicate(&child).context("keeping the VM process's handle")?);
        let exit = Arc::new(Exit {
            status: Mutex::new(None),
            changed: Condvar::new(),
        });
        let vm = Vm {
            pid,
            process: Arc::clone(&process),
            exit: Arc::clone(&exit),
        };
        // `child` closes its own handle here. The copy keeps the process
        // nameable.
        drop(child);
        let spawned = thread::Builder::new()
            .name("child".to_owned())
            .spawn(move || {
                // SAFETY: a process handle this thread holds a reference to.
                while unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) }
                    != WAIT_OBJECT_0
                {}
                let mut code = 0u32;
                // SAFETY: as above, and a place for the code.
                let known = unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } != 0;
                let mut status = exit.lock();
                *status = Some(ExitStatus::from_raw(if known { code } else { u32::MAX }));
                exit.changed.notify_all();
                drop(status);
                gone.raise();
                ended();
            });
        if let Err(err) = spawned {
            // Nothing would ever wait for the child, so it must not stay.
            // SAFETY: a process handle this function holds.
            unsafe { TerminateProcess(vm.process.as_raw_handle(), KILLED) };
            return Err(err).context("starting the thread that waits for the VM process");
        }
        Ok(vm)
    }

    /// Waits for the child to end, for `patience` at most.
    pub(super) fn wait(&self, patience: Duration) -> Option<ExitStatus> {
        let deadline = std::time::Instant::now() + patience;
        let mut status = self.exit.lock();
        while status.is_none() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            status = self
                .exit
                .changed
                .wait_timeout(status, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        *status
    }

    /// Ends the child if it still runs, and waits for it.
    pub(super) fn kill(&self) -> ExitStatus {
        let mut status = self.exit.lock();
        if status.is_none() {
            // SAFETY: a process handle this value holds, which names the VM
            // process whether it has ended or not.
            unsafe { TerminateProcess(self.process.as_raw_handle(), KILLED) };
        }
        loop {
            if let Some(status) = *status {
                return status;
            }
            status = self
                .exit
                .changed
                .wait(status)
                .unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// A handle of this process's own to the child's process.
fn duplicate(child: &Child) -> io::Result<OwnedHandle> {
    let mut copy = std::ptr::null_mut();
    // SAFETY: valid handles, and a place for the copy.
    let done = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            child.as_raw_handle(),
            GetCurrentProcess(),
            &mut copy,
            0,
            FALSE,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: DuplicateHandle made it, and nothing else owns it.
    Ok(unsafe { OwnedHandle::from_raw_handle(copy) })
}

/// Nothing to block on Windows: Ctrl events come to a handler, which
/// [`on_stop_signals`] installs.
pub(super) fn block_stop_signals() -> io::Result<StopSignals> {
    Ok(())
}

/// Where the console's Ctrl handler sends what it was told, by name.
static CTRL_EVENTS: OnceLock<Mutex<Sender<&'static str>>> = OnceLock::new();

unsafe extern "system" fn on_ctrl(event: u32) -> i32 {
    let name = match event {
        CTRL_C_EVENT => "Ctrl+C",
        CTRL_BREAK_EVENT => "Ctrl+Break",
        CTRL_CLOSE_EVENT => "the console closing",
        _ => return FALSE,
    };
    if let Some(sender) = CTRL_EVENTS.get() {
        let _ = sender.lock().unwrap_or_else(|p| p.into_inner()).send(name);
    }
    // Handled: the process is not ended for it. Except the console closing,
    // after which Windows ends the process as soon as this returns, and at
    // its own deadline, some seconds on, if it does not. So this waits for
    // the shutdown the event started to end the process first.
    if event == CTRL_CLOSE_EVENT {
        thread::sleep(Duration::from_secs(30));
    }
    1
}

/// Starts the `signals` thread, which calls `taken` with the name of each
/// Ctrl event the console sends, the way the stop signals come on Unix.
pub(super) fn on_stop_signals(
    _set: StopSignals,
    taken: impl Fn(&'static str) + Send + 'static,
) -> io::Result<thread::JoinHandle<()>> {
    let (sender, receiver) = channel();
    if CTRL_EVENTS.set(Mutex::new(sender)).is_err() {
        return Err(io::Error::other("the Ctrl handler is installed already"));
    }
    // SAFETY: a handler that lives as long as the process.
    if unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    thread::Builder::new()
        .name("signals".to_owned())
        .spawn(move || {
            for name in receiver {
                taken(name);
            }
        })
}

/// Takes this process's byte of the sandbox's lock, and checks that no VM
/// process of an earlier supervisor still holds its own. Windows cannot
/// hand an open file to a child the way Unix passes a descriptor, so the
/// starter passes none and this process locks the file itself.
pub(super) fn adopt_lock(fd: Option<enclo_sys::fs::RawFile>, path: &Path) -> Result<Lock> {
    if fd.is_some() {
        bail!("--lock-fd is not taken on Windows");
    }
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening the lock file {}", path.display()))?;
    let in_use = || anyhow::anyhow!("the sandbox is in use: another process holds its lock");
    if !enclo_sys::fs::lock_byte_within(&lock, SUPERVISOR_BYTE, LOCK_PATIENCE)
        .context("locking the sandbox")?
    {
        return Err(in_use());
    }
    // The VM's byte is free, or a VM of an earlier supervisor still runs on
    // the disk. It is the VM process's to take, so it is given back at once.
    let vm_byte = crate::vm::VM_BYTE;
    if !enclo_sys::fs::try_lock_byte(&lock, vm_byte).context("locking the sandbox")? {
        return Err(in_use());
    }
    enclo_sys::fs::unlock_byte(&lock, vm_byte).context("locking the sandbox")?;
    Ok(lock)
}
