//! The commands the agent is running, by stream.
//!
//! One lock guards the whole table, and three things rely on what is done
//! under it:
//!
//! - A spawn holds it from before the fork until the entry is in. The reaper
//!   takes it before it collects a process, so it can never meet a child that
//!   has exited and is not in the table yet.
//! - The reaper collects a process and marks its entry as exited under one
//!   hold. A signal is sent under the same lock and only to an entry that is
//!   still running, so it can never reach a process group whose number the
//!   kernel has given to somebody else.
//! - A shutdown closes the table under it, so no command starts once the
//!   agent has begun to end every process.
//!
//! Nothing here makes a system call, so the rules are tested on any host.

// The agent proper is built for Linux only. On another host this module is
// compiled for its tests and the binary uses none of it.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::HashMap;
use std::fmt;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use crate::flow::{Credit, Queue};

/// How many commands may be open at once. The shim allows half of this, so
/// the limit is met only by a shim that lost count.
pub const MAX_STREAMS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The command's first process has not been collected. Its process group
    /// exists and is the command's.
    Running,
    /// The first process was collected. Output may still be on its way, and
    /// the stream stays taken until the exit frame is written.
    Exited,
}

pub struct Entry {
    pub pid: i32,
    /// The same number as `pid`: every command leads its own group.
    pub pgid: i32,
    pub state: State,
    /// Where the reaper sends the wait status of the first process.
    pub status: Sender<i32>,
    /// The command's stdin, when it asked for one.
    pub stdin: Option<Arc<Queue>>,
    /// The credit for the command's stdout, when the shim limits it.
    pub credit: Option<Arc<Credit>>,
}

/// Why a command cannot be started on a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    ControlStream,
    InUse,
    Full,
    ShuttingDown,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::ControlStream => f.write_str("stream 0 is the control stream"),
            Refusal::InUse => f.write_str("the stream is already running a command"),
            Refusal::Full => write!(f, "{MAX_STREAMS} commands are already open"),
            Refusal::ShuttingDown => f.write_str("the sandbox is shutting down"),
        }
    }
}

#[derive(Default)]
pub struct Slots {
    entries: HashMap<u32, Entry>,
    closed: bool,
    /// Counts spawn attempts. The reaper sleeps on it when it has no child
    /// to wait for.
    spawns: u64,
}

impl Slots {
    /// Whether a command may start on `stream`. A spawn asks under the lock
    /// and inserts under the same hold.
    pub fn check(&self, stream: u32) -> Result<(), Refusal> {
        if stream == 0 {
            return Err(Refusal::ControlStream);
        }
        if self.closed {
            return Err(Refusal::ShuttingDown);
        }
        if self.entries.contains_key(&stream) {
            return Err(Refusal::InUse);
        }
        if self.entries.len() >= MAX_STREAMS {
            return Err(Refusal::Full);
        }
        Ok(())
    }

    pub fn insert(&mut self, stream: u32, entry: Entry) -> Result<(), Refusal> {
        self.check(stream)?;
        self.entries.insert(stream, entry);
        Ok(())
    }

    pub fn by_pid(&self, pid: i32) -> Option<u32> {
        self.entries
            .iter()
            .find(|(_, entry)| entry.pid == pid && entry.state == State::Running)
            .map(|(&stream, _)| stream)
    }

    /// Records that the process was collected and hands its wait status to
    /// the command's finisher. Returns false for a process that is no
    /// command's first: an orphan the agent inherited as PID 1.
    pub fn mark_exited(&mut self, pid: i32, status: i32) -> bool {
        let Some(stream) = self.by_pid(pid) else {
            return false;
        };
        let entry = self.entries.get_mut(&stream).expect("found by pid");
        entry.state = State::Exited;
        // The finisher is gone only when its thread could not be started,
        // and then the entry is on its way out too.
        let _ = entry.status.send(status);
        true
    }

    pub fn remove(&mut self, stream: u32) -> Option<Entry> {
        self.entries.remove(&stream)
    }

    /// The process group to signal for `stream`, and only while its first
    /// process is uncollected. After that the number may belong to anyone.
    pub fn signal_target(&self, stream: u32) -> Option<i32> {
        self.entries
            .get(&stream)
            .filter(|entry| entry.state == State::Running)
            .map(|entry| entry.pgid)
    }

    pub fn stdin(&self, stream: u32) -> Option<Arc<Queue>> {
        self.entries.get(&stream)?.stdin.clone()
    }

    pub fn credit(&self, stream: u32) -> Option<Arc<Credit>> {
        self.entries.get(&stream)?.credit.clone()
    }

    /// Refuses every later command. There is no way back: a shutdown ends
    /// with the guest.
    pub fn close(&mut self) {
        self.closed = true;
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Lets a waiting sender or pump of every command go, for a shutdown
    /// that is about to end the processes they serve.
    pub fn release_all(&self) {
        for entry in self.entries.values() {
            if let Some(credit) = &entry.credit {
                credit.close();
            }
        }
    }
}

#[derive(Default)]
pub struct Table {
    slots: Mutex<Slots>,
    spawned: Condvar,
}

impl Table {
    pub fn new() -> Table {
        Table::default()
    }

    pub fn lock(&self) -> MutexGuard<'_, Slots> {
        // A panic in another thread leaves the table as it was between two
        // whole steps, so it is still good to use.
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// How many spawns were tried so far. The reaper reads this before it
    /// asks the kernel for a child.
    pub fn spawns(&self) -> u64 {
        self.lock().spawns
    }

    /// Called under the lock by a spawn, whether or not it made a child.
    pub fn note_spawn(&self, slots: &mut Slots) {
        slots.spawns += 1;
        self.spawned.notify_all();
    }

    /// Blocks until a spawn was tried after `seen` was read. The reaper
    /// calls this when the kernel says there is no child at all. Comparing
    /// the count, and not only waiting for a wake-up, covers a spawn that
    /// happened between the kernel's answer and this call.
    pub fn wait_for_spawn(&self, seen: u64) {
        let mut slots = self.lock();
        while slots.spawns == seen {
            slots = self
                .spawned
                .wait(slots)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

/// Whether a line of `/proc/<pid>/stat` describes a process that can still
/// hold the workload's files open: a userspace process that is not a zombie.
///
/// A shutdown waits for every such process to go before it unmounts. Kernel
/// threads never go, and a zombie holds nothing: it has let go of its files
/// and only waits to be collected. An empty `cmdline` cannot make this
/// call, because a process on its way out has one while its files are open.
pub fn stat_holds_files(stat: &str) -> bool {
    const PF_KTHREAD: u64 = 0x0020_0000;
    // The command name sits in parentheses and may itself hold spaces and
    // parentheses, so the fields are counted from the last one that closes.
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next().unwrap_or("");
    // After the state: ppid, pgrp, session, tty_nr, tpgid, then flags.
    let flags = fields.nth(5).and_then(|text| text.parse::<u64>().ok());
    let Some(flags) = flags else {
        return false;
    };
    !matches!(state, "Z" | "X") && flags & PF_KTHREAD == 0
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, channel};
    use std::thread;
    use std::time::Duration;

    use super::*;

    fn entry(pid: i32) -> (Entry, Receiver<i32>) {
        let (status, rx) = channel();
        (
            Entry {
                pid,
                pgid: pid,
                state: State::Running,
                status,
                stdin: None,
                credit: None,
            },
            rx,
        )
    }

    #[test]
    fn the_control_stream_a_stream_in_use_and_a_full_table_are_refused() {
        let mut slots = Slots::default();
        assert_eq!(
            slots.insert(0, entry(10).0).unwrap_err(),
            Refusal::ControlStream
        );
        slots.insert(1, entry(11).0).unwrap();
        assert_eq!(slots.insert(1, entry(12).0).unwrap_err(), Refusal::InUse);

        for stream in 2..=MAX_STREAMS as u32 {
            slots.insert(stream, entry(100 + stream as i32).0).unwrap();
        }
        assert_eq!(slots.insert(999, entry(13).0).unwrap_err(), Refusal::Full);
        // A stream that ended makes room again, and its number is free.
        assert!(slots.remove(1).is_some());
        slots.insert(999, entry(13).0).unwrap();
        slots.remove(2).unwrap();
        slots.insert(1, entry(14).0).unwrap();
    }

    #[test]
    fn a_closed_table_takes_no_command() {
        let mut slots = Slots::default();
        slots.insert(1, entry(11).0).unwrap();
        slots.close();
        assert_eq!(
            slots.insert(2, entry(12).0).unwrap_err(),
            Refusal::ShuttingDown
        );
        // What was running is still there to be signalled and finished.
        assert_eq!(slots.signal_target(1), Some(11));
        assert!(!slots.is_empty());
    }

    #[test]
    fn a_signal_reaches_only_a_command_whose_first_process_is_uncollected() {
        let mut slots = Slots::default();
        let (first, status) = entry(40);
        slots.insert(7, first).unwrap();
        assert_eq!(slots.signal_target(7), Some(40));
        assert_eq!(slots.signal_target(8), None);

        assert!(slots.mark_exited(40, 9));
        assert_eq!(status.recv().unwrap(), 9);
        // The stream is still open, for its last output. The group number
        // is not the command's any more, so nothing may be sent to it.
        assert_eq!(slots.signal_target(7), None);
        assert_eq!(slots.check(7).unwrap_err(), Refusal::InUse);

        // The kernel may hand the same pid to a later process. It is then
        // no command's, and the old entry is not marked a second time.
        assert!(!slots.mark_exited(40, 0));
        assert!(status.try_recv().is_err());
    }

    #[test]
    fn a_process_the_table_does_not_know_is_an_orphan() {
        let mut slots = Slots::default();
        slots.insert(1, entry(11).0).unwrap();
        assert_eq!(slots.by_pid(11), Some(1));
        assert_eq!(slots.by_pid(12), None);
        assert!(!slots.mark_exited(12, 0));
        assert_eq!(slots.signal_target(1), Some(11));
    }

    #[test]
    fn the_reaper_sleeps_until_a_spawn_is_tried() {
        let table = Arc::new(Table::new());
        let seen = table.spawns();
        let waiter = {
            let table = Arc::clone(&table);
            thread::spawn(move || table.wait_for_spawn(seen))
        };
        thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished());
        {
            let mut slots = table.lock();
            table.note_spawn(&mut slots);
        }
        waiter.join().unwrap();
        // A spawn that happened before the wait began is not slept through.
        table.wait_for_spawn(seen);
    }

    #[test]
    fn only_a_live_userspace_process_holds_files() {
        let shell = "812 (sh) S 1 812 812 0 -1 4194560 120 0 0 0 0 0 0 0 20 0 1 0 500 1 2 3";
        assert!(stat_holds_files(shell));
        let odd_name = "813 (a) b) (c) R 1 813 813 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 5 1 2";
        assert!(stat_holds_files(odd_name));
        let zombie = "814 (sleep) Z 1 814 814 0 -1 4227084 0 0 0 0 0 0 0 0 20 0 1 0 5 0 0";
        assert!(!stat_holds_files(zombie));
        let kernel_thread = "2 (kthreadd) S 0 0 0 0 -1 2129984 0 0 0 0 0 0 0 0 20 0 1 0 0 0 0";
        assert!(!stat_holds_files(kernel_thread));
        // A line that cannot be read is a process that went away meanwhile.
        assert!(!stat_holds_files(""));
        assert!(!stat_holds_files("815 (x) S 1"));
    }
}
