//! The reconciler: what `state.db` says, against what runs.
//!
//! It runs when the daemon starts and every few seconds after, and
//! [`observe`] runs for one sandbox after an operation that may have
//! changed it. One pass:
//!
//! - **Adopts.** A sandbox directory with no row gets one, in the state its
//!   supervisor is in. That is every sandbox when the daemon first starts
//!   on a home the interim command used, and those it left running are
//!   adopted running: the daemon talks to their supervisors as the interim
//!   command did.
//! - **Follows.** A row whose VM came up, because a command booted it, is
//!   marked running. A row that should have a VM and whose VM is gone is
//!   marked by how the VM ended, from `last.json`: `stopped` with the
//!   reason for a stop that was asked for, an idle timeout or a shutdown
//!   from inside, and `failed` for a VM that died, failed to boot or was
//!   lost. With no `last.json` written after the row last changed, the
//!   supervisor died with the VM: `failed` with `host_restarted` when the
//!   host booted since, and `shim_exited` when it did not.
//! - **Expires.** A sandbox past its deadline is stopped and removed. Its
//!   supervisor stops it at the deadline itself, daemon or no daemon, so
//!   this is the removal and a backstop for a supervisor too old to know
//!   deadlines.
//! - **Purges.** A row whose directory is gone is deleted.
//!
//! What it leaves out: restarting anything. Nothing restarts a sandbox
//! that failed, as the runtime document says.

use anyhow::Result;
use enclo_ctl::Reason;
use enclo_store::SandboxRow;
use serde_json::json;

use super::sandboxes::adopted_row;
use super::{Daemon, now_secs};
use crate::id::SandboxId;
use crate::store::{self, Info, State};
use crate::vm;

/// What one pass found, for the idle check.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// A sandbox is up, on its way up or down, being made or removed.
    pub busy: bool,
    pub sandboxes: usize,
}

/// One pass over every sandbox.
pub fn pass(d: &Daemon) -> Result<Found> {
    let mut expired = Vec::new();
    let found = {
        let _all = d.changing.write().unwrap_or_else(|p| p.into_inner());
        let infos = store::list(&d.home)?;
        let rows = d.db().sandboxes()?;
        let now = now_secs();
        let boot = host_boot_secs();
        let mut busy = false;
        for info in &infos {
            let row = rows.iter().find(|r| r.id == info.meta.id);
            match row {
                None => adopt(d, info, now),
                Some(row) => follow(d, info, row, now, boot),
            }
            busy |= info.state != State::Stopped
                || row.is_some_and(|r| matches!(r.state.as_str(), "creating" | "removing"));
            if row.and_then(|r| r.expires_at).is_some_and(|at| at <= now) {
                expired.push(info.meta.id.clone());
            }
        }
        for row in &rows {
            if !infos.iter().any(|info| info.meta.id == row.id) {
                d.db().delete_sandbox(&row.id)?;
                d.event("sandbox.removed", Some(&row.id), json!({"reason": "gone"}));
            }
        }
        Found {
            busy,
            sandboxes: infos.len(),
        }
    };
    for id in expired {
        if let Ok(id) = SandboxId::parse(&id) {
            expire(d, &id);
        }
    }
    Ok(found)
}

/// Brings one sandbox's row in line with what runs. Errors are logged:
/// this runs after an operation, which has its own outcome to report.
pub fn observe(d: &Daemon, id: &SandboxId) {
    let outcome = (|| -> Result<()> {
        let Some(info) = store::list(&d.home)?
            .into_iter()
            .find(|info| info.meta.id == id.as_str())
        else {
            return Ok(());
        };
        let row = d.db().sandbox(id.as_str())?;
        match row {
            Some(row) => follow(d, &info, &row, now_secs(), host_boot_secs()),
            None => adopt(d, &info, now_secs()),
        }
        Ok(())
    })();
    if let Err(err) = outcome {
        eprintln!("enclod: looking at {id}: {err:#}");
    }
}

fn adopt(d: &Daemon, info: &Info, now: i64) {
    let state = match info.state {
        State::Starting => "starting",
        State::Running => "running",
        State::Stopping => "stopping",
        State::Stopped | State::Busy => "stopped",
    };
    let row = adopted_row(&info.meta, state, now);
    if let Err(err) = d.db().insert_sandbox(&row) {
        eprintln!("enclod: adopting {}: {err:#}", info.meta.id);
        return;
    }
    d.event(
        "sandbox.adopted",
        Some(&info.meta.id),
        json!({"state": state}),
    );
}

fn follow(d: &Daemon, info: &Info, row: &SandboxRow, now: i64, boot: Option<i64>) {
    let id = info.meta.id.as_str();
    let up = match info.state {
        State::Starting => Some("starting"),
        State::Running => Some("running"),
        State::Stopping => Some("stopping"),
        State::Stopped | State::Busy => None,
    };
    if let Some(up) = up {
        if row.state != up && !matches!(row.state.as_str(), "creating" | "removing") {
            let _ = d.db().set_state(id, &[], up, None, now);
            if up == "running" && !matches!(row.state.as_str(), "starting" | "stopping") {
                d.event("sandbox.started", Some(id), json!({}));
            }
        }
        return;
    }
    if info.state == State::Busy
        || !matches!(row.state.as_str(), "running" | "starting" | "stopping")
    {
        return;
    }
    let Ok(sandbox) = SandboxId::parse(id) else {
        return;
    };
    let paths = d.home.sandbox(&sandbox);
    let last = vm::read_last(&paths)
        .filter(|last| (last.ended_unix_ms / 1000) as i64 + 2 >= row.state_changed_at);
    let (state, reason) = ended(last.map(|l| l.reason), row.state_changed_at, boot);
    if d.db()
        .set_state(id, &[&row.state], state, Some(reason), now)
        .unwrap_or(false)
    {
        let kind = if state == "failed" {
            "sandbox.failed"
        } else {
            "sandbox.stopped"
        };
        d.event(kind, Some(id), json!({"reason": reason}));
    }
}

/// The state and reason of a row whose VM went away, from how `last.json`
/// says it ended, if it was written after the row last changed, and when
/// the host booted.
pub fn ended(
    last: Option<Reason>,
    changed_at: i64,
    host_boot: Option<i64>,
) -> (&'static str, &'static str) {
    match last {
        Some(reason @ (Reason::VmDied | Reason::BootFailed | Reason::Lost)) => {
            ("failed", reason.as_str())
        }
        Some(reason) => ("stopped", reason.as_str()),
        None if host_boot.is_some_and(|boot| boot > changed_at) => ("failed", "host_restarted"),
        None => ("failed", "shim_exited"),
    }
}

/// Stops and removes a sandbox past its deadline.
fn expire(d: &Daemon, id: &SandboxId) {
    let _changing = d.changing.read().unwrap_or_else(|p| p.into_inner());
    let _ = vm::shutdown(&d.home, id, 0, Reason::Stop);
    match store::remove(&d.home, id, true) {
        Ok(()) => {
            let _ = d.db().delete_sandbox(id.as_str());
            d.event("sandbox.expired", Some(id.as_str()), json!({}));
        }
        Err(err) => eprintln!("enclod: removing {id} at its time to live: {err:#}"),
    }
}

/// When the host last booted, in Unix seconds.
pub fn host_boot_secs() -> Option<i64> {
    #[cfg(target_os = "macos")]
    {
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut size = std::mem::size_of::<libc::timeval>();
        let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
        // SAFETY: the pointers and sizes describe `mib` and `tv`.
        let done = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&mut tv as *mut libc::timeval).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (done == 0 && tv.tv_sec > 0).then_some(tv.tv_sec)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        stat.lines()
            .find_map(|line| line.strip_prefix("btime "))
            .and_then(|secs| secs.trim().parse().ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vm_that_went_away_is_stopped_or_failed_by_how_it_ended() {
        assert_eq!(
            ended(Some(Reason::Idle), 100, Some(10)),
            ("stopped", "idle")
        );
        assert_eq!(
            ended(Some(Reason::Guest), 100, Some(10)),
            ("stopped", "guest")
        );
        assert_eq!(
            ended(Some(Reason::VmDied), 100, Some(10)),
            ("failed", "vm_died")
        );
        assert_eq!(
            ended(Some(Reason::BootFailed), 100, None),
            ("failed", "boot_failed")
        );
    }

    #[test]
    fn a_vm_with_no_word_of_its_end_was_lost_to_a_reboot_or_to_its_supervisor() {
        assert_eq!(ended(None, 100, Some(200)), ("failed", "host_restarted"));
        assert_eq!(ended(None, 100, Some(50)), ("failed", "shim_exited"));
        assert_eq!(ended(None, 100, None), ("failed", "shim_exited"));
    }

    #[test]
    fn the_host_says_when_it_booted() {
        let boot = host_boot_secs().unwrap();
        assert!(boot > 1_500_000_000 && boot <= now_secs(), "{boot}");
    }
}
