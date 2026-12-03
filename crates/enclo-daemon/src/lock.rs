//! The one lock of a sandbox: whether a VM, or something about to touch
//! its disk, is there.
//!
//! Two VMs on one ext4 image corrupt it. The guard is `flock` on the
//! sandbox's `lock` file, taken without blocking.
//!
//! A flock belongs to the open file, not to the process that opened it, and
//! a child process that inherits the descriptor shares it. That is the whole
//! design: whoever starts a VM locks the file and hands the descriptor to
//! the supervisor it starts, which hands it to the VM process. The lock is
//! held until the last of them is gone, whatever happens to the process
//! that asked. So "is a VM up" is the same question as "can the lock be
//! taken", and `ls`, `stop` and `rm` ask it that way. The files beside it,
//! `vm.json` and the control socket, only say more about a VM the lock
//! says is there.
//!
//! The lock is also held for a moment, or for the length of a copy, by
//! things that are not a VM: a listing that looks, a removal, a copy of the
//! disk for `new --from`, the start of a boot. A caller that finds it held
//! and cannot reach a supervisor waits a little before it concludes
//! anything.
//!
//! Nothing here unlocks. A holder lets go by closing its descriptor, which
//! frees the lock only when it was the last one. An explicit unlock would
//! free it for every holder at once, and a VM that was still running would
//! then share its disk with the next one.
//!
//! What this does not do: wait in a queue. A caller that finds the lock held
//! is told so and decides for itself.
//!
//! Windows has no descriptor to hand down, and its lock is `LockFileEx` on
//! a range of bytes, held by the handle that took it. There the starter lets
//! go once the supervisor runs, and the supervisor and its VM process each
//! lock a byte of their own: see `enclo-shim`'s `supervisor/windows.rs`. A
//! lock of the whole file, which is what is taken here, conflicts with
//! either, so the question "can the lock be taken" means the same.

use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

/// How long a caller that wants the lock keeps trying before it reports the
/// sandbox as busy. `ls`, `rm` and a waiting `exec` all test the lock by
/// taking it for a moment, and a VM that ended a millisecond ago may still
/// be letting go, so a single failed attempt does not mean a VM is up.
pub const PATIENCE: Duration = Duration::from_millis(150);

/// The same for a caller that only wants to know whether a VM is up. It
/// has to outlast another test of the lock, which takes microseconds, and
/// it is paid once for every busy sandbox in a listing.
const PROBE_PATIENCE: Duration = Duration::from_millis(10);

/// A held lock. Dropping it closes the descriptor, which releases the lock
/// unless a child process inherited the descriptor and still has it open.
#[derive(Debug)]
pub struct Lock {
    // Read on Unix, to hand the descriptor down. On Windows it is only held.
    #[cfg_attr(windows, allow(dead_code))]
    file: File,
}

impl Lock {
    /// One attempt. `Ok(None)` means someone else holds the lock. An error of
    /// kind `NotFound` means the sandbox is gone.
    pub fn try_acquire(path: &Path) -> io::Result<Option<Lock>> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => return Ok(None),
                Err(fs::TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
        }
        // `rm` holds the lock while it deletes the sandbox. A caller that
        // opened the file just before would now hold a lock on a file no
        // directory names. Notice that here instead of working on a ghost.
        if !enclo_sys::fs::same_file(&file, &File::open(path)?)? {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Some(Lock { file }))
    }

    /// Tries until the lock is free or `patience` has passed.
    pub fn acquire_within(path: &Path, patience: Duration) -> io::Result<Option<Lock>> {
        let deadline = Instant::now() + patience;
        loop {
            if let Some(lock) = Lock::try_acquire(path)? {
                return Ok(Some(lock));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Whether something, a VM as a rule, holds the sandbox this lock file
    /// belongs to.
    pub fn is_held(path: &Path) -> io::Result<bool> {
        Ok(Lock::acquire_within(path, PROBE_PATIENCE)?.is_none())
    }

    /// Makes `command`'s child keep this lock open across its exec.
    ///
    /// Rust opens every file close-on-exec. The flag is cleared in the child
    /// only, after the fork, because it is a property of the descriptor and
    /// not of the open file: clearing it in this process would leak the lock
    /// into every other child a thread here happens to start.
    #[cfg(unix)]
    pub fn inherit_into(&self, command: &mut Command) -> RawFd {
        let fd = self.file.as_raw_fd();
        // SAFETY: the closure runs in the forked child before exec and makes
        // one fcntl call, which is async-signal-safe and touches no memory.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        fd
    }

    /// A second descriptor for the same open file, which holds the same
    /// lock. The tests hand one to a stand-in for a supervisor, the way a
    /// real one inherits it.
    #[cfg(test)]
    pub fn share(&self) -> io::Result<Lock> {
        Ok(Lock {
            file: self.file.try_clone()?,
        })
    }

    /// Takes over a descriptor inherited from the process that locked it.
    /// Checks that it really is `path` and that the lock really is held.
    #[cfg(unix)]
    pub fn inherited(fd: RawFd, path: &Path) -> io::Result<Lock> {
        // SAFETY: `fstat` only reads the descriptor table, and the result is
        // checked before the number is treated as a file this process owns.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if fd < 3 || unsafe { libc::fstat(fd, &mut stat) } != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("descriptor {fd} is not an inherited lock"),
            ));
        }
        let named = fs::metadata(path)?;
        if (stat.st_dev as u64, stat.st_ino as u64) != (named.dev(), named.ino()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("descriptor {fd} is not {}", path.display()),
            ));
        }
        // Locking again through the same open file succeeds when it already
        // holds the lock, and fails when some other open file holds it.
        if !flock(fd, libc::LOCK_EX | libc::LOCK_NB)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{} is locked by someone else", path.display()),
            ));
        }
        // SAFETY: the checks above show `fd` is an open descriptor that was
        // handed to this process to own.
        Ok(Lock {
            file: unsafe { File::from_raw_fd(fd) },
        })
    }
}

/// `Ok(false)` means the lock is held elsewhere.
#[cfg(unix)]
fn flock(fd: RawFd, operation: i32) -> io::Result<bool> {
    loop {
        // SAFETY: flock takes no pointers.
        if unsafe { libc::flock(fd, operation) } == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::WouldBlock => return Ok(false),
            io::ErrorKind::Interrupted => {}
            _ => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn lock_file(tmp: &TempDir) -> std::path::PathBuf {
        let path = tmp.path().join("lock");
        fs::write(&path, b"").unwrap();
        path
    }

    #[test]
    fn a_second_taker_is_refused_until_the_first_lets_go() {
        let tmp = TempDir::new("lock-basic");
        let path = lock_file(&tmp);

        let first = Lock::try_acquire(&path).unwrap().unwrap();
        assert!(Lock::try_acquire(&path).unwrap().is_none());
        assert!(Lock::is_held(&path).unwrap());

        drop(first);
        assert!(!Lock::is_held(&path).unwrap());
        assert!(Lock::try_acquire(&path).unwrap().is_some());
    }

    #[test]
    fn patience_outlasts_a_lock_that_is_about_to_be_released() {
        let tmp = TempDir::new("lock-patience");
        let path = lock_file(&tmp);

        let held = Lock::try_acquire(&path).unwrap().unwrap();
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            drop(held);
        });
        let got = Lock::acquire_within(&path, Duration::from_secs(5)).unwrap();
        assert!(got.is_some());
        releaser.join().unwrap();
    }

    #[test]
    fn a_missing_lock_file_means_the_sandbox_is_gone() {
        let tmp = TempDir::new("lock-missing");
        let err = Lock::try_acquire(&tmp.path().join("lock")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_lock_on_a_replaced_file_is_not_handed_out() {
        let tmp = TempDir::new("lock-replaced");
        let path = lock_file(&tmp);
        // Open the file, then swap another one in under the same name, as a
        // remove and a create in between would.
        let stale = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"").unwrap();
        assert!(!enclo_sys::fs::same_file(&stale, &File::open(&path).unwrap()).unwrap());
        // The new file locks fine.
        assert!(Lock::try_acquire(&path).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_inherits_the_descriptor_keeps_the_lock() {
        let tmp = TempDir::new("lock-inherit");
        let path = lock_file(&tmp);

        let lock = Lock::try_acquire(&path).unwrap().unwrap();
        let mut command = Command::new("sleep");
        command.arg("0.4");
        lock.inherit_into(&mut command);
        let mut child = command.spawn().unwrap();

        // This process lets go. The child still has the file open, so the
        // lock is still held.
        drop(lock);
        assert!(Lock::try_acquire(&path).unwrap().is_none());

        child.wait().unwrap();
        assert!(Lock::try_acquire(&path).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn no_holder_can_free_the_lock_for_the_others() {
        let tmp = TempDir::new("lock-shared");
        let path = lock_file(&tmp);

        // Three holders of one lock, as a runner, a shim and a VM are.
        let lock = Lock::try_acquire(&path).unwrap().unwrap();
        let mut children = Vec::new();
        for seconds in ["0.3", "0.6"] {
            let mut command = Command::new("sleep");
            command.arg(seconds);
            lock.inherit_into(&mut command);
            children.push(command.spawn().unwrap());
        }
        // The first lets go, then the second ends. The third still runs,
        // so the lock is still held.
        drop(lock);
        assert!(Lock::try_acquire(&path).unwrap().is_none());
        children[0].wait().unwrap();
        assert!(Lock::try_acquire(&path).unwrap().is_none());
        assert!(Lock::is_held(&path).unwrap());

        children[1].wait().unwrap();
        assert!(Lock::try_acquire(&path).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn an_inherited_descriptor_is_checked_before_it_is_trusted() {
        let tmp = TempDir::new("lock-check");
        let path = lock_file(&tmp);
        let other = tmp.path().join("other");
        fs::write(&other, b"").unwrap();

        // Standard streams and closed descriptors are never a lock.
        assert!(Lock::inherited(1, &path).is_err());
        assert!(Lock::inherited(9_999, &path).is_err());

        // An open file that is not the lock file.
        let wrong = File::open(&other).unwrap();
        assert!(Lock::inherited(wrong.as_raw_fd(), &path).is_err());
    }
}
