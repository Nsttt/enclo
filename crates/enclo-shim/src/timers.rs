//! The `timer` thread of a serving supervisor: what has to be looked at
//! now and then rather than when something happens.
//!
//! Once a second it asks whether the VM has been idle for its timeout, and
//! marks a freeze whose time has passed. It sets the guest's clock again
//! when the host's wall clock and its monotonic clock have drifted apart,
//! which is what a host that slept looks like: the monotonic clock stood
//! still and the wall clock did not. Every five seconds it checks that the
//! sandbox still exists, by the lock file's link count, and every ten that
//! the host volume has room. And it keeps `shim.log` from growing without
//! end.
//!
//! [`Timer::tick`] takes the time as arguments, so a test can say what time
//! it is.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use enclo_ctl::Reason;
use enclo_sys::fs::RawFile;

use crate::jobs::{Jobs, Phase};

pub const TICK: Duration = Duration::from_secs(1);

/// How far the two clocks may drift apart before the guest's is set again.
const CLOCK_DRIFT: Duration = Duration::from_secs(2);

/// `shim.log` is cut back to its last [`LOG_KEEP`] bytes once it is over
/// this.
pub const LOG_MAX: u64 = 1 << 20;
pub const LOG_KEEP: u64 = 64 * 1024;

/// The lock's descriptor or handle, which the `timer` thread only looks at.
#[derive(Clone, Copy)]
struct Raw(RawFile);

// SAFETY: a handle is a number any thread may use, and the supervisor keeps
// the lock open for its whole life.
unsafe impl Send for Raw {}

pub struct Timer {
    jobs: Arc<Jobs>,
    /// The sandbox's lock, whose link count drops to zero when the sandbox
    /// directory is removed.
    lock_fd: Option<Raw>,
    /// `shim.log`, when this process's stderr is that file.
    log: Option<PathBuf>,
    last: Option<(Instant, SystemTime)>,
    ticks: u64,
}

impl Timer {
    pub fn new(jobs: Arc<Jobs>, lock_fd: Option<RawFile>, log: Option<PathBuf>) -> Timer {
        Timer {
            jobs,
            lock_fd: lock_fd.map(Raw),
            log,
            last: None,
            ticks: 0,
        }
    }

    /// Does what is due at `now`, with `wall` the wall clock at the same
    /// moment.
    pub fn tick(&mut self, now: Instant, wall: SystemTime) {
        self.ticks += 1;
        if self.jobs.deadline_check(wall) {
            say!("enclo-shim: the sandbox's time to live ran out, so the VM is stopped");
        }
        self.jobs.idle_check(now);
        self.jobs.freeze_check(now);

        if let Some((mono_then, wall_then)) = self.last.replace((now, wall)) {
            let mono = now.saturating_duration_since(mono_then);
            let drift = match wall.duration_since(wall_then) {
                Ok(walked) => walked.abs_diff(mono),
                // The wall clock went back.
                Err(back) => back.duration() + mono,
            };
            if drift > CLOCK_DRIFT
                && let Some(mux) = self.jobs.mux()
                && self.jobs.phase() == Phase::Serving
            {
                let unix_ns = wall
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos() as u64);
                if mux.clock(unix_ns).is_ok() {
                    say!(
                        "enclo-shim: the host's clocks drifted {}s apart, so the guest's clock \
                         was set again",
                        drift.as_secs()
                    );
                }
            }
        }

        if self.ticks.is_multiple_of(5)
            && let Some(Raw(fd)) = self.lock_fd
            && removed(fd)
        {
            say!("enclo-shim: the sandbox was removed, so the VM is ended at once");
            self.jobs.request_shutdown(Reason::Removed, 0);
        }

        if self.ticks.is_multiple_of(10)
            && let Ok(free) = self.jobs.free_bytes()
            && free < self.jobs.config.min_free_bytes / 2
        {
            say!(
                "enclo-shim: the host volume has {} MiB free, so the VM is shut down before \
                 its disk is",
                free >> 20
            );
            self.jobs.request_shutdown(Reason::HostDiskLow, 5000);
        }

        if let Some(log) = &self.log {
            let _ = cap_log(enclo_sys::fs::stderr_raw(), log, LOG_MAX, LOG_KEEP);
        }
    }
}

/// Starts the `timer` thread, which ticks every `tick` until the VM is
/// gone. The duties counted in ticks, such as the five of the lock check,
/// scale with it.
pub fn start(mut timer: Timer, tick: Duration) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("timer".to_owned())
        .spawn(move || {
            while timer.jobs.phase() != Phase::Gone {
                thread::sleep(tick);
                timer.tick(Instant::now(), SystemTime::now());
            }
        })
}

/// Whether the file open as `fd` has no name left.
pub fn removed(fd: RawFile) -> bool {
    // SAFETY: the supervisor holds the lock open for its whole life.
    enclo_sys::fs::removed(&*unsafe { enclo_sys::fs::borrow(fd) })
}

/// Cuts the log open as `fd` back to its last `keep` bytes once it is over
/// `max`, if `fd` is the file at `path`. Says whether it cut.
///
/// The check against the path keeps this from cutting a file that only
/// happens to be this process's stderr. The supervisor and the VM process
/// both append to the log through the one open file, so the cut is seen by
/// both, and what either writes next lands at the new end.
pub fn cap_log(fd: RawFile, path: &std::path::Path, max: u64, keep: u64) -> io::Result<bool> {
    // SAFETY: the descriptor is borrowed for the length of this call and
    // never closed here.
    let file = unsafe { enclo_sys::fs::borrow(fd) };
    let ours = file.metadata()?;
    if !ours.is_file() || !enclo_sys::fs::same_file(&file, &File::open(path)?)? {
        return Ok(false);
    }
    if ours.len() <= max {
        return Ok(false);
    }
    let mut tail = Vec::new();
    let mut reader = File::open(path)?;
    reader.seek(SeekFrom::Start(ours.len().saturating_sub(keep)))?;
    reader.take(keep).read_to_end(&mut tail)?;
    // Cut through the descriptor that was checked, never through the path,
    // which something that got out of the VM could have made a link to
    // another file since.
    #[cfg(unix)]
    file.set_len(0)?;
    // On Windows a handle that may only append cannot change a file's
    // length, so the cut is through a handle of its own, which is checked
    // in turn and opens no link. What `fd` writes next goes to the new end
    // all the same.
    #[cfg(windows)]
    {
        use enclo_sys::fs::NoFollow;
        let cut = std::fs::OpenOptions::new()
            .write(true)
            .no_follow()
            .open(path)?;
        if !enclo_sys::fs::same_file(&cut, &file)? {
            return Ok(false);
        }
        cut.set_len(0)?;
    }
    (&*file).write_all(&tail)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::jobs::tests::{AgentOptions, bench, bench_with};

    #[test]
    fn the_idle_timer_fires_by_the_clock_it_is_given() {
        let bench = bench_with(
            "timer-idle",
            AgentOptions::default(),
            true,
            Duration::from_secs(3),
        );
        let mut timer = Timer::new(Arc::clone(&bench.jobs), None, None);
        let start = *crate::mux::lock(&bench.now);
        let wall = SystemTime::now();
        timer.tick(start + Duration::from_secs(2), wall);
        assert_eq!(bench.jobs.phase(), Phase::Serving);
        timer.tick(
            start + Duration::from_secs(3),
            wall + Duration::from_secs(1),
        );
        assert_eq!(bench.jobs.end().map(|e| e.reason), Some(Reason::Idle));
    }

    #[test]
    fn a_clock_that_jumped_is_sent_to_the_guest_and_a_steady_one_is_not() {
        let bench = bench("timer-clock", AgentOptions::default(), true);
        let mut timer = Timer::new(Arc::clone(&bench.jobs), None, None);
        let (mono, wall) = (Instant::now(), SystemTime::now());
        timer.tick(mono, wall);
        timer.tick(mono + TICK, wall + TICK);
        // The host slept for an hour: its monotonic clock stood still.
        timer.tick(mono + TICK * 2, wall + Duration::from_secs(3600));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let clocks = bench
                .log
                .kinds()
                .into_iter()
                .filter(|k| *k == "clock")
                .count();
            if clocks == 1 {
                break;
            }
            assert!(Instant::now() < deadline, "{clocks} clock frames");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_removed_lock_file_ends_the_vm_at_its_next_check() {
        let bench = bench("timer-removed", AgentOptions::default(), true);
        let path = bench.dir.join("lock");
        fs::write(&path, b"").unwrap();
        let lock = File::open(&path).unwrap();
        let mut timer = Timer::new(
            Arc::clone(&bench.jobs),
            Some(enclo_sys::fs::raw(&lock)),
            None,
        );
        let (mono, wall) = (Instant::now(), SystemTime::now());
        for tick in 0..5 {
            timer.tick(mono + TICK * tick, wall + TICK * tick);
        }
        assert_eq!(bench.jobs.end(), None);
        fs::remove_file(&path).unwrap();
        for tick in 5..10 {
            timer.tick(mono + TICK * tick, wall + TICK * tick);
        }
        let end = bench.jobs.end().unwrap();
        assert_eq!((end.reason, end.grace_ms), (Reason::Removed, 0));
        drop(lock);
    }

    #[test]
    fn a_host_volume_nearly_full_shuts_the_vm_down() {
        let bench = bench("timer-full", AgentOptions::default(), true);
        let mut timer = Timer::new(Arc::clone(&bench.jobs), None, None);
        bench.free.store(
            bench.jobs.config.min_free_bytes / 2 - 1,
            std::sync::atomic::Ordering::SeqCst,
        );
        let (mono, wall) = (Instant::now(), SystemTime::now());
        for tick in 0..10 {
            timer.tick(mono + TICK * tick, wall + TICK * tick);
        }
        assert_eq!(
            bench.jobs.end().map(|e| e.reason),
            Some(Reason::HostDiskLow)
        );
    }

    #[test]
    fn the_log_is_cut_to_its_end_and_only_when_it_is_the_named_file() {
        let dir = std::env::temp_dir().join(format!("enclo-timer-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shim.log");
        let mut content = Vec::new();
        for i in 0..2000 {
            content.extend_from_slice(format!("line {i:05}\n").as_bytes());
        }
        fs::write(&path, &content).unwrap();
        let file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        let fd = enclo_sys::fs::raw(&file);
        // Under the limit: nothing happens.
        assert!(!cap_log(fd, &path, 1 << 20, 100).unwrap());
        assert!(cap_log(fd, &path, 1000, 100).unwrap());
        let kept = fs::read(&path).unwrap();
        assert_eq!(kept.len(), 100);
        assert!(content.ends_with(&kept));
        // What is written next lands after the end that was kept.
        (&file).write_all(b"next\n").unwrap();
        assert!(fs::read(&path).unwrap().ends_with(b"line 01999\nnext\n"));
        // Another file under the name is not this descriptor's.
        let other = dir.join("other.log");
        fs::write(&other, vec![b'x'; 5000]).unwrap();
        assert!(!cap_log(fd, &other, 1000, 100).unwrap());
        assert_eq!(fs::read(&other).unwrap().len(), 5000);
        drop(file);
        fs::remove_dir_all(dir).unwrap();
    }
}
