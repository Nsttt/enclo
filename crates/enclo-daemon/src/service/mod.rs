//! What the daemon does for each route, as blocking functions over the
//! sandbox directories, their supervisors and `state.db`.
//!
//! The HTTP layer, `server.rs`, runs each of these on a blocking thread.
//! They call the same functions the interim command called in its own
//! process (`store`, `vm`, `exec`, `push`, `pull`, `transfer`), and add
//! what only a daemon can: a row in `state.db` for every sandbox, its
//! labels, time to live and last known state, admission against the
//! host's capacity, and events.
//!
//! - [`sandboxes`]: create, list, get, remove, stop, start, change, prune.
//! - [`execs`]: start, run, read output by offset, end.
//! - [`files`]: one file in and out, a directory's entries, tar in and
//!   out, removal.
//! - [`reconcile`]: what the database says against what runs.
//!
//! The database records intent and last known state, and the supervisors
//! are the truth about what runs. Every operation that makes or removes a
//! sandbox directory holds [`Daemon::changing`] for reading, and the
//! reconciler holds it for writing, so it never sees a directory without
//! its row in the middle of a create.

pub mod execs;
pub mod files;
pub mod reconcile;
pub mod sandboxes;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use enclo_store::Store;
use serde_json::json;

use crate::capacity::{Admission, Budget};
use crate::clock;
use crate::home::Home;
use crate::images;
use crate::policy;

/// The version of this daemon, which every client reads.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The version the daemon reports. `ENCLO_DAEMON_REPORT_VERSION` changes
/// it, and is for the end-to-end test of the handoff to a newer client,
/// which needs an older daemon than the build it tests.
pub fn reported_version() -> String {
    std::env::var("ENCLO_DAEMON_REPORT_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| VERSION.to_owned())
}

/// How long a daemon with nothing to do stays up, by default.
pub const IDLE_EXIT: Duration = Duration::from_secs(10 * 60);
/// The variable that changes it, in seconds.
pub const IDLE_EXIT_VAR: &str = "ENCLO_DAEMON_IDLE_EXIT_SECS";

/// The daemon's state, shared by every request.
pub struct Daemon {
    pub home: Home,
    store: Mutex<Store>,
    pub budget: Budget,
    pub admission: Admission,
    /// Held for reading by an operation that makes or removes a sandbox
    /// directory, and for writing by the reconciler.
    pub changing: RwLock<()>,
    pub started_unix: u64,
    pub idle_exit: Duration,
    last_request: Mutex<Instant>,
    in_flight: AtomicUsize,
    next_request: AtomicU64,
    exiting: AtomicBool,
    /// The system daemon of a deployed host, under systemd: it never exits
    /// when idle and no client may ask it to.
    pub system: bool,
}

impl Daemon {
    /// Opens `state.db` in the home's data directory and writes the fixed
    /// rows.
    pub fn open(home: Home) -> Result<Daemon> {
        let data = home.root().join("data");
        crate::files::ensure_private_dir(&data)
            .with_context(|| format!("creating {}", data.display()))?;
        let store = Store::open(&data.join("state.db"))?;
        let budget = Budget::measure();
        let now = now_secs();
        store.seed(
            VERSION,
            &json!({"cpus": budget.cpus, "memory_mib": budget.memory_mib}),
            now,
        )?;
        for p in policy::ALL {
            store.ensure_policy(policy::id_of(p), p.as_str(), policy::default_action_of(p))?;
        }
        store.ensure_image(
            images::BUNDLED_ID,
            "bundled:rootfs.erofs",
            std::env::consts::ARCH,
            images::BUNDLED_NAME,
            now,
        )?;
        store.prune_events(now)?;
        let idle_exit = std::env::var(IDLE_EXIT_VAR)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(IDLE_EXIT, Duration::from_secs);
        Ok(Daemon {
            home,
            store: Mutex::new(store),
            budget,
            admission: Admission::default(),
            changing: RwLock::new(()),
            started_unix: now as u64,
            idle_exit,
            last_request: Mutex::new(Instant::now()),
            in_flight: AtomicUsize::new(0),
            next_request: AtomicU64::new(1),
            exiting: AtomicBool::new(false),
            system: false,
        })
    }

    /// The store. Held only for the queries of one step, never across a
    /// boot or a wait.
    pub fn db(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Records an event, and only logs a failure to: an event is never
    /// worth failing the request it describes.
    pub fn event(&self, kind: &str, resource: Option<&str>, detail: serde_json::Value) {
        if let Err(err) = self.db().event(kind, resource, &detail, now_secs()) {
            eprintln!("enclod: recording {kind}: {err:#}");
        }
    }

    /// A request began. The id names it in the log.
    pub fn begin(&self) -> u64 {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        *self.last_request.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
        self.next_request.fetch_add(1, Ordering::Relaxed)
    }

    /// A request ended.
    pub fn end(&self) {
        *self.last_request.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    /// Whether no request is under way and none came for the idle period.
    /// A system daemon is never quiet: systemd keeps it running.
    pub fn quiet(&self) -> bool {
        !self.system
            && self.in_flight.load(Ordering::SeqCst) == 0
            && self
                .last_request
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .elapsed()
                >= self.idle_exit
    }

    /// Asks the daemon to exit at its next look.
    pub fn exit(&self) {
        self.exiting.store(true, Ordering::SeqCst);
    }

    pub fn is_exiting(&self) -> bool {
        self.exiting.load(Ordering::SeqCst)
    }
}

/// Now, in Unix seconds.
pub fn now_secs() -> i64 {
    (clock::now_unix_ms() / 1000) as i64
}

/// Unix seconds as RFC 3339.
pub fn rfc3339(secs: i64) -> String {
    clock::rfc3339(secs.max(0) as u64)
}
