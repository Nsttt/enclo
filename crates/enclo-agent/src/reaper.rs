//! Collects every process that exits in the guest.
//!
//! As PID 1 the agent is the parent of its commands and of every orphan in
//! the guest, and a process nobody collects stays a zombie. One thread does
//! all the collecting, because two would take each other's exit statuses:
//! a `waitpid(-1)` beside a wait for one command gets that command's status
//! first as often as not.
//!
//! It also must not collect a child that a spawn in progress still means to
//! put in the table. So it looks before it takes: `waitid` with `WNOWAIT`
//! names a child that has exited and leaves it there, then the table's lock
//! is taken, which a spawn holds from its fork until its entry is in, and
//! only then is that one child collected. See `table.rs`.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use crate::sys;
use crate::table::Table;

/// Runs for as long as the guest does.
pub fn run(table: Arc<Table>) -> ! {
    loop {
        // Read before the kernel is asked, so a spawn that lands between
        // its answer and the wait below is noticed.
        let seen = table.spawns();
        let pid = match sys::waitid_peek() {
            Ok(pid) => pid,
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                // No child at all. One can only come from a spawn.
                table.wait_for_spawn(seen);
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("enclo-agent: waiting for a child failed: {e}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };

        let mut slots = table.lock();
        match sys::reap(pid) {
            // A command's first process, whose finisher now has the status,
            // or an orphan, whose status nobody wants.
            Ok(Some(status)) => {
                slots.mark_exited(pid, status);
            }
            // Its number went to a new process between the look and the
            // lock. There is nothing to collect yet.
            Ok(None) => {
                drop(slots);
                std::thread::sleep(Duration::from_millis(1));
            }
            // The standard library collected it: a child that could not
            // run its program is waited for inside the failed spawn.
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {}
            Err(e) => eprintln!("enclo-agent: collecting process {pid} failed: {e}"),
        }
    }
}
