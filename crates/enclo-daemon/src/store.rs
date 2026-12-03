//! The sandbox store: create, find, list and remove sandboxes.
//!
//! A sandbox is a directory under `$ENCLO_HOME/sandboxes` holding a disk, a
//! `meta.json` that describes it, and a lock file. Creating one copies the
//! template disk, as a copy-on-write clone where the filesystem has that, so
//! a new sandbox costs almost nothing until it is written to.
//!
//! A sandbox's size is bounded by the machine it is on: no more vCPUs than
//! the host has cores, and no more memory than half of what the host has.
//! Guest memory is host memory, so without the bound one `create` could ask
//! for more than the machine can give.
//!
//! A sandbox that asks for no size gets 2 vCPUs and 2048 MiB. The variables
//! `ENCLO_CPUS` and `ENCLO_MEMORY_MIB` change that for a whole machine, and
//! they are read here and nowhere else, so the command line and the MCP
//! server cannot disagree about what a new sandbox is.
//!
//! What this file leaves out: running anything. Commands are in `exec.rs`
//! and the VM in `vm.rs`. The store asks `vm::state` what a sandbox's VM is
//! doing, for a listing and before a removal, and `vm::shutdown` to power
//! one off before its directory goes.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;

use enclo_sys::fs::{NoFollow, OpenOptionsExt};
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::clock;
use crate::config;
use crate::error::{Code, code_of, coded, coded_retry, is_retry};
use crate::exec;
use crate::files;
use crate::home::{Dist, Home, SandboxPaths};
use crate::id::{Name, SandboxId};
use crate::lock::{self, Lock};
use crate::policy::Policy;
use crate::vm::{self, View};

pub const DEFAULT_CPUS: u8 = 2;
pub const DEFAULT_MEMORY_MIB: u32 = 2048;
/// Wolfi boots in far less, but a shell and a package manager do not.
pub const MIN_MEMORY_MIB: u32 = 128;

/// The environment variables that size a new sandbox when nothing else does:
/// no flag, no tool argument and no sandbox to copy. They are for a host the
/// defaults fit badly. On a virtual machine a sandbox boots slower the more
/// memory it has, and there a smaller default saves seconds on every command.
pub const CPUS_VAR: &str = "ENCLO_CPUS";
pub const MEMORY_VAR: &str = "ENCLO_MEMORY_MIB";

/// The word that stands for the last sandbox created.
pub const CURRENT: &str = "current";

/// How many times `create` draws a new id when the one it drew is taken.
const ID_ATTEMPTS: usize = 8;

/// How long a removal waits for a VM it shut down to let go of the lock.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// The prefixes of the two kinds of directory under `sandboxes` that are not
/// sandboxes: one being assembled by `create`, and one being deleted by
/// `remove`. Each can hold a whole disk.
const STAGING_PREFIX: &str = ".new-";
const TRASH_PREFIX: &str = ".rm-";
/// How old a staging directory must be to be deleted when its name does not
/// say which process was making it.
const STALE_STAGING: Duration = Duration::from_secs(10 * 60);

/// `meta.json`: what a sandbox is, fixed when it is created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    /// When it was created, as RFC 3339 in UTC.
    pub created: String,
    pub cpus: u8,
    pub memory_mib: u32,
    /// Whether the guest gets a network device: the policy is not `none`.
    /// Kept beside `policy` so that an older enclo reads the sandbox.
    pub network: bool,
    /// The network policy, `public`, `open` or `none`. A meta.json written
    /// before policies existed has none, and its `network` says which of
    /// `public` and `none` it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    /// The image it boots, as it was asked for: `python:3.12`. `None` is
    /// the release's bundled root image. That was Alpine until D40 made it
    /// Wolfi, so a sandbox made before then boots its Alpine disk on Wolfi
    /// and should be made again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The root image it boots from, when it is not the bundled one. The
    /// sandbox's disk is an overlay on it, so a copy keeps the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_image: Option<String>,
    /// The image's environment, `NAME=value`, which every command starts
    /// with before enclo's own defaults and the command's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_env: Vec<String>,
    /// The sandbox whose disk this one started as a copy of.
    pub forked_from: Option<String>,
    pub label: Option<String>,
    /// How long its VM stays up with no command, in seconds. Zero means
    /// for ever, and `None` the default of the machine. A meta.json written
    /// by 0.1.0 has no such field and reads as `None`.
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    /// Its name, which works wherever its id does. A meta.json written by
    /// 0.1.0 has none.
    #[serde(default)]
    pub name: Option<String>,
}

impl Meta {
    /// The sandbox's network policy. One whose `policy` an older enclo
    /// cannot have written, or a newer one wrote and this one does not
    /// know, falls back to what `network` says, which is never wider than
    /// `public`.
    pub fn policy(&self) -> Policy {
        match self.policy.as_deref().map(str::parse::<Policy>) {
            Some(Ok(policy)) if (policy != Policy::None) == self.network => policy,
            _ if self.network => Policy::Public,
            _ => Policy::None,
        }
    }
}

/// A built image a new sandbox boots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageChoice {
    /// As it was asked for.
    pub name: String,
    pub root: std::path::PathBuf,
    pub env: Vec<String>,
}

/// What `create` is asked for. A field left as `None` takes its value from
/// the sandbox being forked, or the default when there is none.
#[derive(Clone, Debug, Default)]
pub struct CreateOptions {
    pub cpus: Option<u8>,
    pub memory_mib: Option<u32>,
    /// The network policy, which must have been through `policy::admit`.
    /// `None` keeps what a copy's source has, or `public`.
    pub policy: Option<Policy>,
    /// The image, built. `None` keeps what a copy's source has, or the
    /// bundled Wolfi.
    pub image: Option<ImageChoice>,
    /// The image as a client names it, `python:3.12`, for the daemon to
    /// pull and build into `image`. `store::create` does not read it.
    pub image_ref: Option<String>,
    /// Start from a copy of this sandbox's disk instead of an empty one.
    pub from: Option<SandboxId>,
    pub label: Option<String>,
    /// The idle timeout, in seconds. See [`Meta::idle_timeout_secs`].
    pub idle_timeout_secs: Option<u64>,
    /// A name, which must be free.
    pub name: Option<Name>,
    /// Whether `current` should mean the new sandbox from now on.
    pub make_current: bool,
}

/// What a sandbox's VM is doing, as `ls` shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Stopped,
    Starting,
    Running,
    Stopping,
    /// Held by something that is not a VM: a copy, a removal, or a command
    /// of an older enclo.
    Busy,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Stopped => "stopped",
            State::Starting => "starting",
            State::Running => "running",
            State::Stopping => "stopping",
            State::Busy => "busy",
        }
    }

    /// The state and the number of running commands of a view.
    pub fn of(view: View) -> (State, usize) {
        match view {
            View::Stopped => (State::Stopped, 0),
            View::Starting => (State::Starting, 0),
            View::Running { commands } => (State::Running, commands),
            View::Stopping => (State::Stopping, 0),
            View::Busy => (State::Busy, 0),
        }
    }
}

/// A sandbox's state for a table: `running (2)` for one with two commands.
pub fn state_word(state: State, commands: usize) -> String {
    match state {
        State::Running if commands > 0 => format!("running ({commands})"),
        other => other.as_str().to_owned(),
    }
}

/// One row of `enclo ls`.
#[derive(Clone, Debug, Serialize)]
pub struct Info {
    #[serde(flatten)]
    pub meta: Meta,
    /// When it was last used: a command started, or its VM shut down.
    /// `None` if it never was.
    pub last_used: Option<String>,
    /// Space the sandbox really takes on the host: its disk, which for a
    /// sparse or cloned file is far less than its size, and the output and
    /// logs of its commands.
    pub disk_bytes: u64,
    /// The size of its disk as the guest sees it.
    pub disk_size_bytes: u64,
    /// Whether its VM is up, whether or not a command runs.
    pub running: bool,
    pub state: State,
    /// How many commands are running in it now.
    pub commands: usize,
    /// Whether `current` means this sandbox.
    pub current: bool,
    /// When it was last used, or made when it never was, in seconds since
    /// the epoch: what prune measures age by.
    #[serde(skip)]
    pub active_secs: u64,
}

/// The most vCPUs a sandbox may have on this machine: as many as it has
/// cores. More than that only makes the guest slower, and far more makes the
/// hypervisor refuse to start it.
pub fn max_cpus() -> u8 {
    static MAX: OnceLock<u8> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|n| n.get().min(usize::from(u8::MAX)) as u8)
            .unwrap_or(DEFAULT_CPUS)
    })
}

/// The most memory a sandbox may have on this machine: half of what the
/// machine has. A guest's memory is taken from the host as the guest touches
/// it, with nothing in between.
pub fn max_memory_mib() -> u32 {
    static MAX: OnceLock<u32> = OnceLock::new();
    *MAX.get_or_init(|| {
        let Some(bytes) = enclo_sys::process::total_memory() else {
            // A machine that will not say. Eight times the default is more
            // than a harness needs and less than a mistake asks for.
            return DEFAULT_MEMORY_MIB * 8;
        };
        let mib = bytes / (1024 * 1024);
        u32::try_from(mib / 2)
            .unwrap_or(u32::MAX)
            .max(MIN_MEMORY_MIB)
    })
}

pub fn check_cpus(cpus: u8) -> Result<u8> {
    check_cpus_within(cpus, max_cpus())
}

/// The check with the machine's limit passed in.
pub fn check_cpus_within(cpus: u8, max: u8) -> Result<u8> {
    if cpus == 0 {
        return Err(coded(
            Code::InvalidArgument,
            "a sandbox needs at least 1 vCPU".to_owned(),
        ));
    }
    if cpus > max {
        return Err(coded(
            Code::InvalidArgument,
            format!(
                "a sandbox can have at most {max} vCPUs on this machine, one for each of its \
             cores, got {cpus}"
            ),
        ));
    }
    Ok(cpus)
}

pub fn check_memory(memory_mib: u32) -> Result<u32> {
    check_memory_within(memory_mib, max_memory_mib())
}

/// The check with the machine's limit passed in.
pub fn check_memory_within(memory_mib: u32, max: u32) -> Result<u32> {
    if memory_mib < MIN_MEMORY_MIB {
        return Err(coded(
            Code::InvalidArgument,
            format!("a sandbox needs at least {MIN_MEMORY_MIB} MiB of memory, got {memory_mib}"),
        ));
    }
    if memory_mib > max {
        return Err(coded(
            Code::InvalidArgument,
            format!(
                "a sandbox can have at most {max} MiB of memory on this machine, half of what it \
             has, got {memory_mib}"
            ),
        ));
    }
    Ok(memory_mib)
}

/// The vCPUs of a new sandbox that asks for none: what `ENCLO_CPUS` says,
/// then what `enclo config` set, each held to the same limits as `--cpus`,
/// and without either the default, lowered to fit a machine with fewer
/// cores.
pub fn default_cpus(home: &Home) -> Result<u8> {
    let configured = config::load(home)?.cpus;
    default_cpus_from(env::var_os(CPUS_VAR).as_deref(), configured, max_cpus())
}

/// The same for memory, `ENCLO_MEMORY_MIB` and `sandbox.defaults.memory`.
pub fn default_memory_mib(home: &Home) -> Result<u32> {
    let configured = config::load(home)?.memory_mib;
    default_memory_from(
        env::var_os(MEMORY_VAR).as_deref(),
        configured,
        max_memory_mib(),
    )
}

/// Whether the environment or the config sets a size, so a session sandbox
/// copied from a base takes it and not the base's.
pub fn sizes_set(home: &Home) -> Result<(Option<u8>, Option<u32>)> {
    let set = |var: &str| env::var_os(var).is_some_and(|value| !value.is_empty());
    let config = config::load(home)?;
    let cpus = if set(CPUS_VAR) || config.cpus.is_some() {
        Some(default_cpus(home)?)
    } else {
        None
    };
    let memory = if set(MEMORY_VAR) || config.memory_mib.is_some() {
        Some(default_memory_mib(home)?)
    } else {
        None
    };
    Ok((cpus, memory))
}

/// [`default_cpus`] with the variable's value, the configured value and
/// the machine's limit passed in.
fn default_cpus_from(value: Option<&OsStr>, configured: Option<u8>, max: u8) -> Result<u8> {
    match setting(CPUS_VAR, value, "a number of vCPUs")? {
        // Not lowered to fit, as the built-in default is. A number somebody
        // chose and the machine cannot give is refused, not quietly changed.
        Some(cpus) => check_cpus_within(cpus, max).with_context(|| format!("in {CPUS_VAR}")),
        None => match configured {
            Some(cpus) => {
                check_cpus_within(cpus, max).with_context(|| format!("in {}", config::CPUS))
            }
            None => Ok(DEFAULT_CPUS.min(max)),
        },
    }
}

/// [`default_memory_mib`] with the variable's value, the configured value
/// and the machine's limit passed in.
fn default_memory_from(value: Option<&OsStr>, configured: Option<u32>, max: u32) -> Result<u32> {
    match setting(MEMORY_VAR, value, "a size in MiB")? {
        Some(memory_mib) => {
            check_memory_within(memory_mib, max).with_context(|| format!("in {MEMORY_VAR}"))
        }
        None => match configured {
            Some(memory_mib) => check_memory_within(memory_mib, max)
                .with_context(|| format!("in {}", config::MEMORY)),
            None => Ok(DEFAULT_MEMORY_MIB.min(max)),
        },
    }
}

/// Reads a number from the value of an environment variable. A variable that
/// is set but empty counts as unset, as `ENCLO_HOME` does.
fn setting<T: FromStr>(name: &str, value: Option<&OsStr>, what: &str) -> Result<Option<T>> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let text = value.to_string_lossy();
    match text.parse() {
        Ok(number) => Ok(Some(number)),
        Err(_) => bail!("{name} needs {what}, got {text:?}"),
    }
}

/// Deletes what a killed `create` or `remove` left under `sandboxes`. Those
/// directories are not sandboxes, so nothing lists them and nothing else
/// would ever remove them, and each can hold a whole disk.
fn sweep(home: &Home) {
    let Ok(entries) = fs::read_dir(home.sandboxes()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let abandoned = if name.starts_with(TRASH_PREFIX) {
            // Already removed as a sandbox. If its `remove` is still at
            // work, the two delete side by side, which `remove` allows for.
            true
        } else if let Some(rest) = name.strip_prefix(STAGING_PREFIX) {
            staging_is_abandoned(rest, &entry.path())
        } else {
            false
        };
        if abandoned {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Whether the `create` that was assembling a staging directory is gone.
/// `rest` is the directory's name after its prefix: an id, a dash and the
/// process id of its maker.
fn staging_is_abandoned(rest: &str, path: &Path) -> bool {
    let maker = rest
        .rsplit_once('-')
        .and_then(|(_, pid)| pid.parse::<i32>().ok())
        .filter(|&pid| pid > 0);
    match maker {
        Some(pid) => !enclo_sys::process::alive(pid as u32),
        // No maker in the name. Old enough means nobody is still copying.
        None => fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > STALE_STAGING),
    }
}

/// Creates a sandbox and returns its description.
pub fn create(home: &Home, dist: &Dist, options: &CreateOptions) -> Result<Meta> {
    home.ensure()?;
    sweep(home);

    // A fork copies the source's disk. A stopped source is held stopped by
    // its lock for the copy. A running one has its filesystem frozen for
    // the copy instead, which its supervisor does.
    let mut source = None;
    if let Some(from) = &options.from {
        // Read without this machine's limits: a sandbox that is too large
        // to run here can still be copied into one that is not.
        let meta = read_meta(home, from)?;
        let paths = home.sandbox(from);
        let held = Lock::acquire_within(&paths.lock(), lock::PATIENCE)
            .with_context(|| format!("locking sandbox {from}"))?;
        source = Some((meta, paths, held));
    }
    let inherited = source.as_ref().map(|(meta, _, _)| meta);

    // What was asked for, or inherited, is checked against the machine and
    // refused when it does not fit. Only a sandbox that has neither takes
    // the default, so a copy keeps the size of its source whatever the
    // environment says, and a bad variable stops only the calls that read it.
    let cpus = match options.cpus.or(inherited.map(|m| m.cpus)) {
        Some(cpus) => check_cpus(cpus)?,
        None => default_cpus(home)?,
    };
    let memory_mib = match options.memory_mib.or(inherited.map(|m| m.memory_mib)) {
        Some(memory_mib) => check_memory(memory_mib)?,
        None => default_memory_mib(home)?,
    };
    let policy = options
        .policy
        .or(inherited.map(Meta::policy))
        .unwrap_or_default();

    // A name is looked up and taken under one lock, held until the sandbox
    // is in place, so two sandboxes never get the same name.
    let _names = match &options.name {
        Some(name) => {
            let held = names_lock(home)?;
            if let Some(taken) = named(home, name)? {
                return Err(coded(
                    Code::Conflict,
                    format!("sandbox {taken} is already called {name}. Choose another name"),
                ));
            }
            Some(held)
        }
        None => None,
    };

    let id = unused_id(home)?;
    let meta = Meta {
        id: id.to_string(),
        created: clock::rfc3339(clock::now_unix_ms() / 1000),
        cpus,
        memory_mib,
        network: policy != Policy::None,
        policy: Some(policy.as_str().to_owned()),
        // An image with no root is the bundled one, named on purpose: a
        // copy then boots that and not its source's.
        image: match &options.image {
            Some(image) if image.root.as_os_str().is_empty() => None,
            Some(image) => Some(image.name.clone()),
            None => inherited.and_then(|m| m.image.clone()),
        },
        root_image: match &options.image {
            Some(image) if image.root.as_os_str().is_empty() => None,
            Some(image) => Some(image.root.display().to_string()),
            None => inherited.and_then(|m| m.root_image.clone()),
        },
        image_env: match &options.image {
            Some(image) => image.env.clone(),
            None => inherited.map(|m| m.image_env.clone()).unwrap_or_default(),
        },
        forked_from: options.from.as_ref().map(SandboxId::to_string),
        label: options.label.clone(),
        idle_timeout_secs: options.idle_timeout_secs,
        name: options.name.as_ref().map(|name| name.as_str().to_owned()),
    };

    // Assemble under a name that is not an id, then rename into place, so a
    // half-made sandbox is never listed and never run.
    // The name carries this process's id, so a staging directory whose maker
    // was killed can be told from one that is still being filled.
    let staging = SandboxPaths::at(
        home.sandboxes()
            .join(format!("{STAGING_PREFIX}{id}-{}", std::process::id())),
    );
    let built = (|| -> Result<()> {
        files::create_private_dir(staging.dir())
            .with_context(|| format!("creating {}", staging.dir().display()))?;
        match &source {
            Some((_, paths, Some(_))) => clone_disk(&paths.disk(), &staging.disk())?,
            Some((_, paths, None)) => {
                let from = options.from.as_ref().expect("a source has an id");
                clone_running(home, from, &paths.disk(), &staging.disk())?
            }
            None => clone_disk(&dist.template, &staging.disk())?,
        }
        files::create_private(&staging.lock()).context("creating the lock file")?;
        files::create_private_dir(&staging.run_dir()).context("creating the run directory")?;
        files::create_private_dir(&staging.execs()).context("creating the execs directory")?;
        let text = serde_json::to_string_pretty(&meta).context("encoding meta.json")?;
        files::write_atomic(&staging.meta(), format!("{text}\n").as_bytes())
            .context("writing meta.json")?;
        fs::rename(staging.dir(), home.sandbox(&id).dir())
            .with_context(|| format!("publishing sandbox {id}"))
    })();
    if let Err(err) = built {
        let _ = fs::remove_dir_all(staging.dir());
        return Err(err);
    }

    if options.make_current {
        set_current(home, &id)?;
    }
    Ok(meta)
}

/// How long a clone may keep a running sandbox's disk frozen.
const FREEZE_MS: u64 = 120_000;

/// Copies the disk of a running sandbox, with its filesystem frozen so the
/// copy is consistent. A freeze that ended early, by its timeout or a
/// shutdown, means the copy may not be: it is thrown away and taken once
/// more.
fn clone_running(home: &Home, id: &SandboxId, from: &Path, to: &Path) -> Result<()> {
    for attempt in 0..2 {
        let guard = match vm::freeze(home, id, FREEZE_MS) {
            Ok(Some(guard)) => guard,
            // Stopped since the lock was looked at: nothing writes to it,
            // as long as nothing starts it, which the lock sees to.
            Ok(None) => {
                let _held = Lock::acquire_within(&home.sandbox(id).lock(), lock::PATIENCE)?
                    .ok_or_else(|| {
                        coded_retry(
                            Code::Conflict,
                            format!("sandbox {id} is starting. Try again"),
                        )
                    })?;
                return clone_disk(from, to);
            }
            Err(err) if code_of(&err) == Code::Conflict => return Err(err),
            Err(err) => {
                return Err(coded(
                    Code::NotSupported,
                    format!(
                        "sandbox {id} is running and its disk could not be frozen to copy it: \
                         {err:#}. Stop it first with `enclo stop {id}`"
                    ),
                ));
            }
        };
        // What the VM process wrote is in the host's cache. The copy is of
        // the file, so the file is made whole first.
        // Opened for writing: Windows flushes no file through a handle that
        // may only read it.
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(from)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("syncing {}", from.display()))?;
        let copied = clone_disk(from, to);
        let held = guard.release()?;
        copied?;
        if held {
            return Ok(());
        }
        let _ = fs::remove_file(to);
        if attempt == 1 {
            break;
        }
    }
    Err(coded(
        Code::Conflict,
        format!(
            "the copy of sandbox {id} was not consistent twice: its freeze ended before the \
             copy did. Stop it first with `enclo stop {id}`"
        ),
    ))
}

fn unused_id(home: &Home) -> Result<SandboxId> {
    for _ in 0..ID_ATTEMPTS {
        let id = SandboxId::generate()?;
        if !home.sandbox(&id).dir().exists() {
            return Ok(id);
        }
    }
    bail!("could not find an unused sandbox id in {ID_ATTEMPTS} draws, which should not happen")
}

/// Copies a disk image, sharing its blocks with the original where the
/// filesystem can: a clone on APFS, a reflink on Btrfs and XFS. Elsewhere it
/// is a copy that keeps the holes of the sparse file.
#[cfg(windows)]
fn clone_disk(from: &Path, to: &Path) -> Result<()> {
    enclo_sys::fs::copy_sparse(from, to)
        .with_context(|| format!("copying {} to {}", from.display(), to.display()))
}

/// Copies a disk image, sharing its blocks with the original where the
/// filesystem can. On Windows a copy that keeps the holes.
#[cfg(unix)]
fn clone_disk(from: &Path, to: &Path) -> Result<()> {
    // The same commands scripts/m0-exit-test.sh uses. macOS `cp -c` fails
    // on a filesystem without clones, so a plain copy is the second try.
    let attempts: &[&[&str]] = if cfg!(target_os = "macos") {
        &[&["-c"], &[]]
    } else {
        &[&["--reflink=auto", "--sparse=always"]]
    };
    let mut last = String::new();
    for flags in attempts {
        let output = Command::new("cp")
            .args(*flags)
            .arg(from)
            .arg(to)
            .output()
            .context("running cp")?;
        if output.status.success() {
            enclo_sys::fs::set_mode(to, 0o600)
                .with_context(|| format!("setting the mode of {}", to.display()))?;
            return Ok(());
        }
        let _ = fs::remove_file(to);
        last = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    }
    bail!(
        "copying {} to {} failed: {last}",
        from.display(),
        to.display()
    )
}

/// Renames a directory. On Windows a directory cannot be renamed while a
/// file in it is open, and the processes of a VM that just ended, or a
/// scanner looking at what they wrote, can hold one for a moment longer,
/// so a refusal is tried again for a few seconds.
fn rename_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match fs::rename(from, to) {
            Err(e)
                if cfg!(windows)
                    && e.kind() == std::io::ErrorKind::PermissionDenied
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            done => return done,
        }
    }
}

/// Reads a sandbox's `meta.json` and holds it to what this machine can run.
/// The error for a sandbox that is not there says so.
///
/// The limits are checked here as well as in [`create`], so a `meta.json`
/// edited by hand, or made on a larger machine, cannot ask for more.
pub fn load(home: &Home, id: &SandboxId) -> Result<Meta> {
    let meta = read_meta(home, id)?;
    let path = home.sandbox(id).meta();
    check_cpus(meta.cpus).with_context(|| format!("in {}", path.display()))?;
    check_memory(meta.memory_mib).with_context(|| format!("in {}", path.display()))?;
    Ok(meta)
}

/// Reads a sandbox's `meta.json` without this machine's limits, for the
/// callers that boot nothing: listing, and copying a disk.
fn read_meta(home: &Home, id: &SandboxId) -> Result<Meta> {
    let path = home.sandbox(id).meta();
    let bytes = files::read_capped(&path, 64 * 1024)
        .with_context(|| format!("reading {}", path.display()))?
        .ok_or_else(|| {
            coded(
                Code::NotFound,
                format!("sandbox {id} does not exist. `enclo ls` lists the ones that do"),
            )
        })?;
    let meta: Meta =
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
    // The directory name is the id. A meta.json that disagrees was copied
    // or edited by hand, and its other fields are not to be trusted either.
    if meta.id != id.as_str() {
        bail!(
            "{} says it describes {:?}, not {id}",
            path.display(),
            meta.id
        );
    }
    check_cpus_within(meta.cpus, u8::MAX).with_context(|| format!("in {}", path.display()))?;
    check_memory_within(meta.memory_mib, u32::MAX)
        .with_context(|| format!("in {}", path.display()))?;
    Ok(meta)
}

/// The id `current` stands for, if there is one.
pub fn current(home: &Home) -> Result<Option<SandboxId>> {
    let path = home.current_file();
    let Some(bytes) =
        files::read_capped(&path, 256).with_context(|| format!("reading {}", path.display()))?
    else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(&bytes);
    let id = SandboxId::parse(text.trim_end_matches('\n'))
        .with_context(|| format!("{} does not hold a sandbox id", path.display()))?;
    Ok(Some(id))
}

pub fn set_current(home: &Home, id: &SandboxId) -> Result<()> {
    let path = home.current_file();
    files::write_atomic(&path, format!("{id}\n").as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

/// Turns what a user or a harness typed into the id of a sandbox that
/// exists: `current`, an id, or a name.
pub fn resolve(home: &Home, text: &str) -> Result<SandboxId> {
    let id = if text == CURRENT {
        current(home)?
            .ok_or_else(|| anyhow!("there is no current sandbox. Create one with `enclo new`"))?
    } else if let Ok(id) = SandboxId::parse(text) {
        id
    } else if let Ok(name) = Name::parse(text) {
        return named(home, &name)?.ok_or_else(|| {
            coded(
                Code::NotFound,
                format!("no sandbox is called {name}. `enclo ls` lists the ones there are"),
            )
        });
    } else {
        return Err(coded(
            Code::InvalidArgument,
            format!(
                "{text:?} is neither a sandbox id, such as sb_k3m9x2pq, nor a name, such as dev, \
                 nor `current`"
            ),
        ));
    };
    if !home.sandbox(&id).meta().is_file() {
        if text == CURRENT {
            return Err(coded(
                Code::NotFound,
                format!("the current sandbox {id} no longer exists. Create one with `enclo new`"),
            ));
        }
        return Err(coded(
            Code::NotFound,
            format!("sandbox {id} does not exist. `enclo ls` lists the ones that do"),
        ));
    }
    Ok(id)
}

/// Takes the lock under which names are looked up and given. The file is
/// made when it is missing, and never replaced: a lock file that is
/// replaced no longer excludes the holder of the old one.
pub fn names_lock(home: &Home) -> Result<Lock> {
    let path = home.names_lock();
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .no_follow()
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    Lock::acquire_within(&path, Duration::from_secs(30))
        .with_context(|| format!("locking {}", path.display()))?
        .ok_or_else(|| coded_retry(Code::Conflict, "another sandbox is taking a name"))
}

/// The sandbox called `name`, by a look at every sandbox's meta.json.
pub fn named(home: &Home, name: &Name) -> Result<Option<SandboxId>> {
    let dir = home.sandboxes();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
    };
    for entry in entries.flatten() {
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| SandboxId::parse(name).ok())
        else {
            continue;
        };
        if read_meta(home, &id).is_ok_and(|meta| meta.name.as_deref() == Some(name.as_str())) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// Every sandbox, oldest first.
pub fn list(home: &Home) -> Result<Vec<Info>> {
    let dir = home.sandboxes();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
    };
    sweep(home);
    let current = current(home).ok().flatten();

    let mut all = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
        // Names that are not ids are staging and trash directories.
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| SandboxId::parse(name).ok())
        else {
            continue;
        };
        // A sandbox too large for this machine cannot run here, but it is
        // still listed, so it can be seen and removed.
        let meta = match read_meta(home, &id) {
            Ok(meta) => meta,
            Err(err) => {
                eprintln!("enclo: skipping {id}: {err:#}");
                continue;
            }
        };
        let paths = home.sandbox(&id);
        // The disk, and what the commands left on the host next to it:
        // their output, their logs and the end of the guest console.
        let disk = fs::metadata(paths.disk()).ok();
        let disk_bytes = disk
            .as_ref()
            .map_or(0, |m| enclo_sys::fs::allocated(&paths.disk(), m))
            + files::allocated_bytes(&paths.run_dir())
            + files::allocated_bytes(&paths.execs());
        let view = vm::state(home, &id).unwrap_or(View::Stopped);
        let (state, commands) = State::of(view);
        let used = last_used_secs(&paths);
        let made = fs::metadata(paths.meta())
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        all.push(Info {
            last_used: used.map(clock::rfc3339),
            active_secs: used.unwrap_or(made),
            disk_bytes,
            disk_size_bytes: disk.map_or(0, |m| m.len()),
            running: matches!(state, State::Starting | State::Running | State::Stopping),
            state,
            commands,
            current: current.as_ref() == Some(&id),
            meta,
        });
    }
    all.sort_by(|a, b| (&a.meta.created, &a.meta.id).cmp(&(&b.meta.created, &b.meta.id)));
    Ok(all)
}

/// When the sandbox was last used: the later of what its supervisor last
/// marked on `used` and when its newest exec was asked for. The exec's
/// `request.json`, or the `spec.json` of one 0.1.0 ran.
fn last_used_secs(paths: &SandboxPaths) -> Option<u64> {
    let mtime = |path: &Path| fs::metadata(path).ok()?.modified().ok();
    let newest = exec::numbers(paths).ok().and_then(|n| n.into_iter().max());
    let exec = newest.and_then(|n| {
        let exec = paths.exec(n);
        mtime(&exec.request()).or_else(|| mtime(&exec.old_spec()))
    });
    let at = [mtime(&paths.used()), exec].into_iter().flatten().max()?;
    Some(at.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

/// The labels of sandboxes a tool made for one use: the MCP server's
/// session sandboxes, `enclo run`'s and `enclo doctor`'s.
pub const PRUNABLE_LABELS: [&str; 3] = ["mcp", "run", "doctor"];

/// What `prune` is asked to do.
#[derive(Clone, Debug)]
pub struct PruneOptions {
    /// Remove only sandboxes unused for longer than this. Zero is no age
    /// requirement.
    pub older_than_days: u64,
    /// Remove only sandboxes with one of these labels.
    pub labels: Vec<String>,
    /// Never remove these, as if each were `current`.
    pub keep: Vec<SandboxId>,
    pub dry_run: bool,
    /// Remove at most this many.
    pub limit: Option<usize>,
}

/// What `prune` did, or with `dry_run` would do.
#[derive(Clone, Debug, Default)]
pub struct PruneReport {
    pub removed: Vec<SandboxId>,
    pub kept: Vec<(SandboxId, &'static str)>,
    pub failed: Vec<(SandboxId, String)>,
}

/// Which sandboxes prune removes, and why each other one is kept. Pure, so
/// every rule is tested without a disk. A sandbox is removed only when all
/// hold: a label of `opts`, no name, not the session base, not `current`,
/// not running, and unused for longer than the age.
pub fn prune_candidates(
    infos: &[Info],
    base: Option<&SandboxId>,
    now_secs: u64,
    opts: &PruneOptions,
) -> (Vec<SandboxId>, Vec<(SandboxId, &'static str)>) {
    let mut remove = Vec::new();
    let mut kept = Vec::new();
    for info in infos {
        let Ok(id) = SandboxId::parse(&info.meta.id) else {
            continue;
        };
        let label = info.meta.label.as_deref();
        let why = if !label.is_some_and(|l| opts.labels.iter().any(|x| x == l)) {
            Some("it was not made by a tool for one use")
        } else if info.meta.name.is_some() {
            Some("it has a name")
        } else if base == Some(&id) {
            Some("it is the session base")
        } else if info.current || opts.keep.contains(&id) {
            Some("it is the current sandbox")
        } else if info.state != State::Stopped {
            Some("it is running")
        } else if now_secs.saturating_sub(info.active_secs) < opts.older_than_days * 86400
            || (opts.older_than_days > 0 && info.active_secs > now_secs)
        {
            Some("it was used too recently")
        } else if opts.limit.is_some_and(|limit| remove.len() >= limit) {
            Some("the limit of one prune was reached")
        } else {
            None
        };
        match why {
            Some(why) => kept.push((id, why)),
            None => remove.push(id),
        }
    }
    (remove, kept)
}

/// Removes the sandboxes [`prune_candidates`] picks. Each removal refuses
/// a sandbox whose VM came up meanwhile and goes on to the next.
pub fn prune(home: &Home, opts: &PruneOptions) -> Result<PruneReport> {
    let infos = list(home)?;
    // A base that no longer resolves protects nothing.
    let base = config::load(home)
        .ok()
        .and_then(|config| config.base)
        .and_then(|base| resolve(home, &base).ok());
    let now = clock::now_unix_ms() / 1000;
    let (remove_ids, kept) = prune_candidates(&infos, base.as_ref(), now, opts);
    let mut report = PruneReport {
        kept,
        ..PruneReport::default()
    };
    for id in remove_ids {
        if opts.dry_run {
            report.removed.push(id);
            continue;
        }
        // Taken without waiting: one that is in use is left for next time.
        let free = Lock::try_acquire(&home.sandbox(&id).lock()).ok().flatten();
        let Some(free) = free else {
            report.kept.push((id, "it is in use"));
            continue;
        };
        drop(free);
        match remove(home, &id, false) {
            Ok(()) => report.removed.push(id),
            Err(err) => report.failed.push((id, format!("{err:#}"))),
        }
    }
    Ok(report)
}

/// Removes a sandbox and everything in it. A sandbox whose VM is up is
/// shut down first, at once. One that is running commands is refused,
/// unless `force` is set, and then they go with the VM.
pub fn remove(home: &Home, id: &SandboxId, force: bool) -> Result<()> {
    let paths = home.sandbox(id);
    sweep(home);
    if !paths.dir().is_dir() {
        return Err(coded(
            Code::NotFound,
            format!("sandbox {id} does not exist. `enclo ls` lists the ones that do"),
        ));
    }

    let lock_path = paths.lock();
    let take = |patience| {
        Lock::acquire_within(&lock_path, patience).with_context(|| format!("locking sandbox {id}"))
    };
    // A directory with no lock file is the wreck of a sandbox, left by a
    // removal that was interrupted or by hand. Nothing can be running on
    // it, since every VM starts by taking that lock.
    #[cfg_attr(unix, allow(unused_mut))]
    let mut held = if !lock_path.exists() {
        None
    } else {
        Some(match take(lock::PATIENCE)? {
            Some(held) => held,
            None => {
                match vm::state(home, id)? {
                    View::Running { commands } if commands > 0 && !force => {
                        return Err(coded(
                            Code::Conflict,
                            format!(
                                "sandbox {id} is running {commands} command{}. Wait for {} to \
                                 finish, or pass --force to end {} and remove the sandbox",
                                if commands == 1 { "" } else { "s" },
                                if commands == 1 { "it" } else { "them" },
                                if commands == 1 { "it" } else { "them" },
                            ),
                        ));
                    }
                    View::Busy if !force => {
                        return Err(coded(
                            Code::Conflict,
                            format!(
                                "sandbox {id} is in use: it is being copied or removed, or runs \
                                 a command of an older enclo. Try again in a moment, or pass \
                                 --force to end what runs there"
                            ),
                        ));
                    }
                    _ => {}
                }
                // The look above is from files, and a command can start
                // after it. Without --force the supervisor checks again
                // under its own lock.
                if force {
                    vm::shutdown(home, id, 0, enclo_ctl::Reason::Remove)?;
                } else {
                    vm::shutdown_if_idle(home, id, 0, enclo_ctl::Reason::Remove).map_err(|err| {
                        if code_of(&err) == Code::Conflict && !is_retry(&err) {
                            coded(
                                Code::Conflict,
                                format!(
                                    "sandbox {id} is running commands. Wait for them to finish, \
                                     or pass --force to end them and remove the sandbox"
                                ),
                            )
                        } else {
                            err
                        }
                    })?;
                }
                take(STOP_WAIT)?.ok_or_else(|| {
                    coded(
                        Code::Unavailable,
                        format!(
                            "sandbox {id} is still running {}s after it was shut down",
                            STOP_WAIT.as_secs()
                        ),
                    )
                })?
            }
        })
    };

    // Rename first: it is one step, so the sandbox is either there or not,
    // and a slow delete of a large disk never shows a half-removed sandbox.
    let trash = home
        .sandboxes()
        .join(format!("{TRASH_PREFIX}{id}-{}", std::process::id()));
    // Windows renames no directory a file in it is open in, and the lock is
    // one: there it goes first. Whoever takes it in the instant before the
    // rename makes the rename fail, which is told as a conflict to retry.
    #[cfg(windows)]
    drop(held.take());
    match rename_dir(paths.dir(), &trash) {
        Ok(()) => {}
        Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(coded_retry(
                Code::Conflict,
                format!("sandbox {id} is in use, so it was not removed. Try again in a moment"),
            ));
        }
        Err(e) => return Err(e).with_context(|| format!("removing sandbox {id}")),
    }
    drop(held);
    if let Err(err) = fs::remove_dir_all(&trash) {
        // Another enclo sweeping up at the same moment may have deleted part
        // of it first. Gone is gone, whoever did it.
        if trash.exists() {
            return Err(err).with_context(|| format!("deleting {}", trash.display()));
        }
    }

    if current(home).ok().flatten().as_ref() == Some(id) {
        let _ = fs::remove_file(home.current_file());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Answer, Script, StandIn, TempDir};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    /// A home with a dist whose template is a small file. Nothing here boots
    /// a VM, so the other dist files are never opened.
    fn fixture(name: &str) -> (TempDir, Home, Dist) {
        let tmp = TempDir::new(name);
        let home = Home::at(tmp.path().join("home"));
        let dist = Dist::in_dir(&tmp.path().join("dist"));
        fs::create_dir_all(dist.template.parent().unwrap()).unwrap();
        fs::write(&dist.template, b"template").unwrap();
        (tmp, home, dist)
    }

    fn new_sandbox(home: &Home, dist: &Dist) -> SandboxId {
        let options = CreateOptions {
            make_current: true,
            ..CreateOptions::default()
        };
        SandboxId::parse(&create(home, dist, &options).unwrap().id).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn a_new_sandbox_has_the_layout_and_the_defaults() {
        let (_tmp, home, dist) = fixture("store-create");
        let meta = create(&home, &dist, &CreateOptions::default()).unwrap();
        let id = SandboxId::parse(&meta.id).unwrap();
        // Whatever ENCLO_CPUS and ENCLO_MEMORY_MIB say where the tests run.
        // What the defaults are without them is a test of its own below.
        assert_eq!(
            (meta.cpus, meta.memory_mib, meta.network),
            (
                default_cpus(&home).unwrap(),
                default_memory_mib(&home).unwrap(),
                true
            )
        );
        assert_eq!(
            (meta.forked_from.as_ref(), meta.label.as_ref()),
            (None, None)
        );
        assert!(meta.created.ends_with('Z'), "{}", meta.created);

        let paths = home.sandbox(&id);
        assert_eq!(fs::read(paths.disk()).unwrap(), b"template");
        assert!(paths.lock().is_file());
        assert!(paths.run_dir().is_dir() && paths.execs().is_dir());
        assert_eq!(load(&home, &id).unwrap(), meta);
        // Private to the owner.
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(paths.dir()), 0o700);
        assert_eq!(mode(&paths.disk()), 0o600);
        assert_eq!(mode(&paths.meta()), 0o600);
        // Nothing is left of the staging directory.
        let names: Vec<_> = fs::read_dir(home.sandboxes())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [meta.id.as_str()]);
        // Not asked to be current, so it is not.
        assert_eq!(current(&home).unwrap(), None);
    }

    #[test]
    fn current_follows_the_last_sandbox_made_current() {
        let (_tmp, home, dist) = fixture("store-current");
        let err = format!("{:#}", resolve(&home, "current").unwrap_err());
        assert!(err.contains("enclo new"), "{err}");

        let first = new_sandbox(&home, &dist);
        assert_eq!(resolve(&home, "current").unwrap(), first);
        let second = new_sandbox(&home, &dist);
        assert_eq!(resolve(&home, "current").unwrap(), second);
        // An id still names the sandbox it always did.
        assert_eq!(resolve(&home, first.as_str()).unwrap(), first);

        remove(&home, &second, false).unwrap();
        assert_eq!(current(&home).unwrap(), None);
        let err = format!("{:#}", resolve(&home, "current").unwrap_err());
        assert!(err.contains("no current sandbox"), "{err}");
    }

    #[test]
    fn a_tampered_current_file_is_refused() {
        let (_tmp, home, dist) = fixture("store-tamper");
        new_sandbox(&home, &dist);
        fs::write(home.current_file(), b"../../etc\n").unwrap();
        assert!(resolve(&home, "current").is_err());
        assert!(current(&home).is_err());
        // A current that names a removed sandbox says so.
        fs::write(home.current_file(), b"sb_abcdefgh\n").unwrap();
        let err = format!("{:#}", resolve(&home, "current").unwrap_err());
        assert!(err.contains("no longer exists"), "{err}");
    }

    #[test]
    fn an_unknown_or_malformed_id_is_refused() {
        let (_tmp, home, dist) = fixture("store-resolve");
        new_sandbox(&home, &dist);
        let err = format!("{:#}", resolve(&home, "sb_abcdefgh").unwrap_err());
        assert!(err.contains("does not exist"), "{err}");
        assert!(resolve(&home, "../sb_abcdefgh").is_err());
        assert!(resolve(&home, "").is_err());
    }

    #[test]
    fn a_fork_copies_the_disk_and_inherits_the_shape() {
        let (_tmp, home, dist) = fixture("store-fork");
        // As many vCPUs as any machine that runs the tests has.
        let cpus = max_cpus().min(4);
        let options = CreateOptions {
            cpus: Some(cpus),
            memory_mib: Some(512),
            policy: Some(Policy::None),
            ..CreateOptions::default()
        };
        let parent = SandboxId::parse(&create(&home, &dist, &options).unwrap().id).unwrap();
        fs::write(home.sandbox(&parent).disk(), b"changed by the parent").unwrap();

        let fork = CreateOptions {
            from: Some(parent.clone()),
            memory_mib: Some(1024),
            ..CreateOptions::default()
        };
        let child = create(&home, &dist, &fork).unwrap();
        assert_eq!(child.forked_from.as_deref(), Some(parent.as_str()));
        // Asked for explicitly, then inherited, then inherited.
        assert_eq!(
            (child.memory_mib, child.cpus, child.network),
            (1024, cpus, false)
        );
        let child_id = SandboxId::parse(&child.id).unwrap();
        assert_eq!(
            fs::read(home.sandbox(&child_id).disk()).unwrap(),
            b"changed by the parent"
        );
    }

    /// Writes the `vm.json` a supervisor writes, in this phase.
    fn vm_json(paths: &SandboxPaths, phase: &str) {
        let state = serde_json::json!({
            "v": 1, "state": phase, "pid": 1, "vm_pid": null, "pgid": 1,
            "started_unix_ms": 1, "ready_unix_ms": null, "boot_ms": null,
            "shim_version": "0.2.0", "agent_version": null, "ctl_protocol": 1,
            "idle_timeout_secs": 900, "spec": "x",
        });
        fs::write(paths.vm_state(), state.to_string()).unwrap();
    }

    /// A stand-in supervisor of a running VM that holds the lock, and goes
    /// away when it is told to shut down.
    fn running_vm(paths: &SandboxPaths) -> StandIn {
        let held = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        vm_json(paths, "running");
        let script: Script = Arc::new(|request: &serde_json::Value| match request["op"].as_str() {
            Some("shutdown") => Answer::reply(serde_json::json!({
                "ok": true, "clean": true, "forced": false, "detail": "",
            }))
            .then_exit(),
            _ => Answer::reply(serde_json::json!({"ok": true, "execs": []})),
        });
        StandIn::start(&paths.run_dir(), Some(held), script)
    }

    /// A running VM whose freezes hold or not, or are refused, counting
    /// them.
    fn freezing_vm(paths: &SandboxPaths, held: &'static [bool], refuse: bool) -> StandIn {
        let lock = Lock::try_acquire(&paths.lock()).unwrap().unwrap();
        vm_json(paths, "running");
        let thaws = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let script: Script =
            Arc::new(
                move |request: &serde_json::Value| match request["op"].as_str() {
                    Some("freeze") if refuse => Answer::reply(serde_json::json!({
                        "ok": false, "code": "not_supported", "message": "no fs.freeze",
                    })),
                    Some("freeze") => Answer::reply(serde_json::json!({"ok": true})),
                    Some("thaw") => {
                        let n = thaws.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Answer::reply(
                            serde_json::json!({"ok": true, "held": held[n.min(held.len() - 1)]}),
                        )
                    }
                    _ => Answer::reply(serde_json::json!({"ok": true, "execs": []})),
                },
            );
        StandIn::start(&paths.run_dir(), Some(lock), script)
    }

    #[test]
    fn a_running_sandbox_is_copied_under_a_freeze_that_held() {
        let (_tmp, home, dist) = fixture("store-freeze");
        let id = new_sandbox(&home, &dist);
        let paths = home.sandbox(&id);
        let fork = CreateOptions {
            from: Some(id.clone()),
            ..CreateOptions::default()
        };
        let copies = |home: &Home| list(home).unwrap().len();

        // Held at once: one freeze, one copy.
        let standin = freezing_vm(&paths, &[true], false);
        let made = create(&home, &dist, &fork).unwrap();
        assert_eq!(made.forked_from.as_deref(), Some(id.as_str()));
        assert_eq!(standin.ops(), ["freeze", "thaw"]);
        drop(standin);

        // Not held once: the copy is taken again.
        let standin = freezing_vm(&paths, &[false, true], false);
        create(&home, &dist, &fork).unwrap();
        assert_eq!(standin.ops(), ["freeze", "thaw", "freeze", "thaw"]);
        drop(standin);
        assert_eq!(copies(&home), 3);

        // Never held: conflict, and no copy or staging directory is left.
        let standin = freezing_vm(&paths, &[false], false);
        let err = create(&home, &dist, &fork).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::Conflict);
        drop(standin);
        assert_eq!(copies(&home), 3);
        let staged = fs::read_dir(home.sandboxes())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(STAGING_PREFIX)
            })
            .count();
        assert_eq!(staged, 0);

        // Refused: not_supported, which says to stop it first.
        let standin = freezing_vm(&paths, &[true], true);
        let err = create(&home, &dist, &fork).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::NotSupported);
        assert!(format!("{err:#}").contains("enclo stop"), "{err:#}");
        drop(standin);
    }

    fn info(id: &str, label: Option<&str>, name: Option<&str>, active_secs: u64) -> Info {
        Info {
            meta: Meta {
                id: id.to_owned(),
                created: "2026-11-01T00:00:00Z".to_owned(),
                cpus: 2,
                memory_mib: 2048,
                network: true,
                policy: None,
                image: None,
                root_image: None,
                image_env: Vec::new(),
                forked_from: None,
                label: label.map(str::to_owned),
                idle_timeout_secs: None,
                name: name.map(str::to_owned),
            },
            last_used: None,
            disk_bytes: 0,
            disk_size_bytes: 0,
            running: false,
            state: State::Stopped,
            commands: 0,
            current: false,
            active_secs,
        }
    }

    #[test]
    fn prune_removes_only_old_unnamed_sandboxes_a_tool_made() {
        let day = 86400;
        let now = 100 * day;
        let old = now - 30 * day;
        let mut infos = vec![
            info("sb_aaaaaaaa", Some("mcp"), None, old),
            info("sb_aaaaaaab", Some("run"), None, old),
            info("sb_aaaaaaac", Some("mcp"), Some("keep"), old),
            info("sb_aaaaaaad", Some("mcp"), None, old),
            info("sb_aaaaaaae", None, None, old),
            info("sb_aaaaaaaf", Some("mcp"), None, old),
            info("sb_aaaaaaag", Some("mcp"), None, old),
            info("sb_aaaaaaah", Some("mcp"), None, now - day),
        ];
        infos[5].current = true;
        infos[6].state = State::Running;
        let base = SandboxId::parse("sb_aaaaaaad").unwrap();
        let opts = PruneOptions {
            older_than_days: 14,
            labels: PRUNABLE_LABELS.map(str::to_owned).to_vec(),
            keep: Vec::new(),
            dry_run: false,
            limit: None,
        };
        let (remove, kept) = prune_candidates(&infos, Some(&base), now, &opts);
        let ids = |list: &[SandboxId]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        assert_eq!(ids(&remove), ["sb_aaaaaaaa", "sb_aaaaaaab"]);
        let reasons: Vec<&str> = kept.iter().map(|(_, why)| *why).collect();
        assert_eq!(
            reasons,
            [
                "it has a name",
                "it is the session base",
                "it was not made by a tool for one use",
                "it is the current sandbox",
                "it is running",
                "it was used too recently",
            ]
        );
        // Only the MCP server's, as its start-up prune asks.
        let mcp_only = PruneOptions {
            labels: vec!["mcp".to_owned()],
            keep: Vec::new(),
            ..opts.clone()
        };
        assert_eq!(
            ids(&prune_candidates(&infos, Some(&base), now, &mcp_only).0),
            ["sb_aaaaaaaa"]
        );
        // An age of 0 takes a sandbox used a moment ago too, and a limit
        // stops the count.
        let any_age = PruneOptions {
            older_than_days: 0,
            limit: Some(2),
            ..opts.clone()
        };
        let (remove, kept) = prune_candidates(&infos, Some(&base), now, &any_age);
        assert_eq!(ids(&remove), ["sb_aaaaaaaa", "sb_aaaaaaab"]);
        assert!(
            kept.iter()
                .any(|(_, why)| *why == "the limit of one prune was reached")
        );
    }

    #[test]
    fn names_are_given_once_and_resolve_like_ids() {
        let (_tmp, home, dist) = fixture("store-names");
        let named_options = |name: &str| CreateOptions {
            name: Some(Name::parse(name).unwrap()),
            ..CreateOptions::default()
        };
        let dev = create(&home, &dist, &named_options("dev")).unwrap();
        assert_eq!(resolve(&home, "dev").unwrap().as_str(), dev.id);
        assert_eq!(resolve(&home, &dev.id).unwrap().as_str(), dev.id);
        let err = create(&home, &dist, &named_options("dev")).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::Conflict);
        let err = resolve(&home, "nobody").unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::NotFound);
        let err = resolve(&home, "Not A Name").unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::InvalidArgument);

        // Two at once: one wins and one is told the name is taken.
        let both: Vec<Result<Meta>> = std::thread::scope(|scope| {
            let a = scope.spawn(|| create(&home, &dist, &named_options("race")));
            let b = scope.spawn(|| create(&home, &dist, &named_options("race")));
            vec![a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(both.iter().filter(|r| r.is_ok()).count(), 1);
        let loser = both.into_iter().find_map(Result::err).unwrap();
        assert_eq!(crate::error::code_of(&loser), Code::Conflict);

        // Removing a named sandbox frees its name.
        remove(&home, &SandboxId::parse(&dev.id).unwrap(), false).unwrap();
        create(&home, &dist, &named_options("dev")).unwrap();

        // A meta.json of 0.1.0, with no name, still loads.
        let old =
            SandboxId::parse(&create(&home, &dist, &CreateOptions::default()).unwrap().id).unwrap();
        let path = home.sandbox(&old).meta();
        let text = fs::read_to_string(&path).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        value.as_object_mut().unwrap().remove("name");
        value.as_object_mut().unwrap().remove("idle_timeout_secs");
        fs::write(&path, value.to_string()).unwrap();
        assert_eq!(load(&home, &old).unwrap().name, None);
    }

    #[test]
    fn a_running_sandbox_is_listed_as_running() {
        let (_tmp, home, dist) = fixture("store-busy");
        let id = new_sandbox(&home, &dist);
        let paths = home.sandbox(&id);
        let standin = running_vm(&paths);

        let info = &list(&home).unwrap()[0];
        assert!(info.running);
        assert_eq!((info.state, info.commands), (State::Running, 0));
        fs::create_dir_all(paths.exec(1).dir()).unwrap();
        assert_eq!(list(&home).unwrap()[0].commands, 1);
        drop(standin);
        let info = &list(&home).unwrap()[0];
        assert!(!info.running);
        assert_eq!(info.state, State::Stopped);
    }

    #[test]
    fn remove_takes_a_stopped_sandbox_and_shuts_an_idle_one_down_first() {
        let (_tmp, home, dist) = fixture("store-remove");
        let stopped = new_sandbox(&home, &dist);
        remove(&home, &stopped, false).unwrap();
        assert!(!home.sandbox(&stopped).dir().exists());
        let err = remove(&home, &stopped, false).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::NotFound);

        let idle = new_sandbox(&home, &dist);
        let mut standin = running_vm(&home.sandbox(&idle));
        remove(&home, &idle, false).unwrap();
        assert_eq!(standin.ops(), ["status", "shutdown"]);
        // At once: a removal gives the processes no grace.
        let shutdown = standin.seen.lock().unwrap()[1].clone();
        assert_eq!(shutdown["grace_ms"], 0);
        assert_eq!(shutdown["reason"], "remove");
        standin.wait_gone();
        assert!(!home.sandbox(&idle).dir().exists());
    }

    #[test]
    fn remove_refuses_a_sandbox_with_commands_unless_forced() {
        let (_tmp, home, dist) = fixture("store-remove-busy");
        let id = new_sandbox(&home, &dist);
        let paths = home.sandbox(&id);
        let mut standin = running_vm(&paths);
        fs::create_dir_all(paths.exec(4).dir()).unwrap();

        let err = remove(&home, &id, false).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::Conflict);
        let text = format!("{err:#}");
        assert!(
            text.contains("running 1 command") && text.contains("--force"),
            "{text}"
        );
        assert!(standin.ops().is_empty(), "nothing was asked of the VM");
        assert!(paths.dir().is_dir());

        remove(&home, &id, true).unwrap();
        assert_eq!(standin.ops(), ["status", "shutdown"]);
        standin.wait_gone();
        assert!(!paths.dir().exists());

        // The lock held by something that is not a VM, a copy or a
        // removal, is refused without force.
        let other = new_sandbox(&home, &dist);
        let held = Lock::try_acquire(&home.sandbox(&other).lock())
            .unwrap()
            .unwrap();
        let err = remove(&home, &other, false).unwrap_err();
        assert!(format!("{err:#}").contains("--force"), "{err:#}");
        drop(held);
        remove(&home, &other, false).unwrap();
    }

    #[test]
    fn last_used_is_the_later_of_the_used_file_and_the_newest_command() {
        let (_tmp, home, dist) = fixture("store-last-used");
        let id = new_sandbox(&home, &dist);
        let paths = home.sandbox(&id);
        assert_eq!(last_used_secs(&paths), None);
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let touch = |path: &Path, secs: u64| {
            fs::write(path, b"{}").unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(at(secs))
                .unwrap();
        };
        // An exec of 0.1.0, which has a spec.json and no request.json.
        fs::create_dir_all(paths.exec(1).dir()).unwrap();
        touch(&paths.exec(1).old_spec(), 1_700_000_000);
        assert_eq!(last_used_secs(&paths), Some(1_700_000_000));
        // One of now, with its request.
        fs::create_dir_all(paths.exec(2).dir()).unwrap();
        touch(&paths.exec(2).request(), 1_700_000_100);
        assert_eq!(last_used_secs(&paths), Some(1_700_000_100));
        // The supervisor marked a later use, its shutdown.
        touch(&paths.used(), 1_700_000_500);
        assert_eq!(last_used_secs(&paths), Some(1_700_000_500));
        touch(&paths.used(), 1_600_000_000);
        assert_eq!(last_used_secs(&paths), Some(1_700_000_100));
    }

    #[test]
    fn a_sandbox_made_by_0_1_0_is_read_listed_and_removed() {
        let (_tmp, home, dist) = fixture("store-old");
        let id = new_sandbox(&home, &dist);
        let paths = home.sandbox(&id);
        // Its meta.json, as 0.1.0 wrote it: no idle timeout.
        let old = format!(
            "{{\n  \"id\": \"{id}\",\n  \"created\": \"2026-11-27T16:40:02Z\",\n  \
             \"cpus\": 1,\n  \"memory_mib\": 256,\n  \"network\": true,\n  \
             \"forked_from\": null,\n  \"label\": \"mcp\"\n}}\n"
        );
        fs::write(paths.meta(), &old).unwrap();
        fs::write(paths.runner_pid(), b"999999 3\n").unwrap();
        let meta = load(&home, &id).unwrap();
        assert_eq!((meta.cpus, meta.memory_mib), (1, 256));
        assert_eq!(meta.idle_timeout_secs, None);
        assert_eq!(meta.label.as_deref(), Some("mcp"));
        let info = &list(&home).unwrap()[0];
        assert_eq!(info.state, State::Stopped);
        // Never rewritten by reading it.
        assert_eq!(fs::read_to_string(paths.meta()).unwrap(), old);
        remove(&home, &id, false).unwrap();
    }

    #[test]
    fn bad_sizes_are_refused_with_the_limit() {
        let (_tmp, home, dist) = fixture("store-sizes");
        let options = CreateOptions {
            cpus: Some(0),
            ..CreateOptions::default()
        };
        assert!(create(&home, &dist, &options).is_err());
        let options = CreateOptions {
            memory_mib: Some(64),
            ..CreateOptions::default()
        };
        let err = format!("{:#}", create(&home, &dist, &options).unwrap_err());
        assert!(err.contains("128 MiB"), "{err}");
        // A refused create leaves nothing behind.
        assert_eq!(fs::read_dir(home.sandboxes()).unwrap().count(), 0);
    }

    #[test]
    fn sizes_are_held_to_what_the_machine_has() {
        // The checks themselves, with a machine of 8 cores and 16 GiB.
        assert_eq!(check_cpus_within(8, 8).unwrap(), 8);
        let err = format!("{:#}", check_cpus_within(9, 8).unwrap_err());
        assert!(
            err.contains("at most 8 vCPUs") && err.contains("got 9"),
            "{err}"
        );
        assert!(check_cpus_within(0, 8).is_err());
        assert_eq!(check_memory_within(8192, 8192).unwrap(), 8192);
        let err = format!("{:#}", check_memory_within(8193, 8192).unwrap_err());
        assert!(
            err.contains("at most 8192 MiB") && err.contains("got 8193"),
            "{err}"
        );
        assert!(check_memory_within(64, 8192).is_err());

        // This machine's own limits are sane and the defaults fit in them.
        assert!(max_cpus() >= 1);
        assert!(max_memory_mib() >= MIN_MEMORY_MIB);

        // And `create` applies them. What a model once asked for, and got.
        let (_tmp, home, dist) = fixture("store-limits");
        for memory_mib in [99_999_999, u32::MAX, max_memory_mib().saturating_add(1)] {
            if memory_mib <= max_memory_mib() {
                continue;
            }
            let options = CreateOptions {
                memory_mib: Some(memory_mib),
                ..CreateOptions::default()
            };
            let err = format!("{:#}", create(&home, &dist, &options).unwrap_err());
            assert!(err.contains("at most") && err.contains("MiB"), "{err}");
        }
        if max_cpus() < u8::MAX {
            let options = CreateOptions {
                cpus: Some(u8::MAX),
                ..CreateOptions::default()
            };
            let err = format!("{:#}", create(&home, &dist, &options).unwrap_err());
            assert!(err.contains("vCPUs on this machine"), "{err}");
        }
        assert_eq!(fs::read_dir(home.sandboxes()).unwrap().count(), 0);
    }

    #[test]
    fn the_environment_sets_the_size_of_a_sandbox_that_asks_for_none() {
        let value = |text: &'static str| Some(OsStr::new(text));
        // A machine of 8 cores and 16 GiB. Unset and empty are the same.
        for unset in [None, value("")] {
            assert_eq!(default_cpus_from(unset, None, 8).unwrap(), DEFAULT_CPUS);
            assert_eq!(
                default_memory_from(unset, None, 8192).unwrap(),
                DEFAULT_MEMORY_MIB
            );
        }
        assert_eq!((DEFAULT_CPUS, DEFAULT_MEMORY_MIB), (2, 2048));
        // The built-in defaults are lowered to fit a small machine.
        assert_eq!(default_cpus_from(None, None, 1).unwrap(), 1);
        assert_eq!(default_memory_from(None, None, 1024).unwrap(), 1024);

        assert_eq!(default_cpus_from(value("4"), None, 8).unwrap(), 4);
        assert_eq!(
            default_memory_from(value("1024"), None, 8192).unwrap(),
            1024
        );
        // The limits themselves are allowed, as they are for the flags.
        assert_eq!(default_cpus_from(value("8"), None, 8).unwrap(), 8);
        assert_eq!(default_memory_from(value("128"), None, 8192).unwrap(), 128);
        assert_eq!(
            default_memory_from(value("8192"), None, 8192).unwrap(),
            8192
        );
    }

    #[test]
    fn a_bad_size_in_the_environment_is_refused_by_name() {
        let refused = |outcome: Result<u32>| format!("{:#}", outcome.unwrap_err());
        let cpus =
            |text: &'static str| default_cpus_from(Some(OsStr::new(text)), None, 8).map(u32::from);
        let memory = |text: &'static str| default_memory_from(Some(OsStr::new(text)), None, 8192);

        // Not a number, in the words the flags use.
        for text in ["many", "2.5", "-1", " 2", "2 ", "300", "0x2"] {
            let err = refused(cpus(text));
            assert!(
                err.contains("ENCLO_CPUS needs a number of vCPUs") && err.contains(text),
                "{err}"
            );
        }
        for text in ["lots", "1g", "1024M", "-512", "99999999999"] {
            let err = refused(memory(text));
            assert!(
                err.contains("ENCLO_MEMORY_MIB needs a size in MiB") && err.contains(text),
                "{err}"
            );
        }

        // A number the machine cannot give. It is not lowered to fit: the
        // error names the variable and the limit.
        let err = refused(cpus("0"));
        assert!(
            err.contains("in ENCLO_CPUS") && err.contains("at least 1 vCPU"),
            "{err}"
        );
        let err = refused(cpus("9"));
        assert!(
            err.contains("in ENCLO_CPUS") && err.contains("at most 8 vCPUs"),
            "{err}"
        );
        let err = refused(memory("64"));
        assert!(
            err.contains("in ENCLO_MEMORY_MIB") && err.contains("at least 128 MiB"),
            "{err}"
        );
        let err = refused(memory("8193"));
        assert!(
            err.contains("in ENCLO_MEMORY_MIB") && err.contains("at most 8192 MiB"),
            "{err}"
        );
    }

    #[test]
    fn a_size_that_was_asked_for_or_copied_is_not_the_environments_to_change() {
        // `create` reads the variables only for a sandbox with no size of
        // its own, so these hold whatever they are set to where the tests
        // run, a value that would be refused included.
        let (_tmp, home, dist) = fixture("store-own-size");
        let options = CreateOptions {
            cpus: Some(1),
            memory_mib: Some(256),
            ..CreateOptions::default()
        };
        let meta = create(&home, &dist, &options).unwrap();
        assert_eq!((meta.cpus, meta.memory_mib), (1, 256));
        let fork = CreateOptions {
            from: Some(SandboxId::parse(&meta.id).unwrap()),
            ..CreateOptions::default()
        };
        let copy = create(&home, &dist, &fork).unwrap();
        assert_eq!((copy.cpus, copy.memory_mib), (1, 256));
    }

    #[test]
    fn a_meta_file_edited_past_the_limits_cannot_run_but_can_be_listed_and_removed() {
        let (_tmp, home, dist) = fixture("store-edited");
        let id = new_sandbox(&home, &dist);
        let path = home.sandbox(&id).meta();
        let mut meta: Meta = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if max_memory_mib() == u32::MAX {
            return;
        }
        meta.memory_mib = u32::MAX;
        fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();

        let err = format!("{:#}", load(&home, &id).unwrap_err());
        assert!(
            err.contains("at most") && err.contains("meta.json"),
            "{err}"
        );
        // Still there to be seen, copied down to size, and removed.
        assert_eq!(list(&home).unwrap()[0].meta.memory_mib, u32::MAX);
        let fork = CreateOptions {
            from: Some(id.clone()),
            ..CreateOptions::default()
        };
        let err = format!("{:#}", create(&home, &dist, &fork).unwrap_err());
        assert!(err.contains("at most"), "{err}");
        let fork = CreateOptions {
            from: Some(id.clone()),
            memory_mib: Some(DEFAULT_MEMORY_MIB.min(max_memory_mib())),
            ..CreateOptions::default()
        };
        create(&home, &dist, &fork).unwrap();
        remove(&home, &id, false).unwrap();
    }

    // Unix paths and programs.
    #[cfg(unix)]
    #[test]
    fn what_a_killed_create_or_remove_left_behind_is_swept_up() {
        let (_tmp, home, dist) = fixture("store-sweep");
        let keep = new_sandbox(&home, &dist);
        let dir = home.sandboxes();
        // A process id that is certainly not running: this child has been
        // waited for, so its number is free.
        let mut child = Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();

        let leftovers = [
            format!(".rm-sb_abcdefgh-{dead}"),
            format!(".rm-sb_abcdefgj-{}", std::process::id()),
            format!(".new-sb_abcdefgk-{dead}"),
        ];
        // Kept: a staging directory whose maker is alive, which is this
        // process, and a fresh one with no maker in its name.
        let live = [
            format!(".new-sb_abcdefgm-{}", std::process::id()),
            ".new-sb_abcdefgn".to_owned(),
        ];
        let fill = || {
            for name in leftovers.iter().chain(&live) {
                fs::create_dir_all(dir.join(name)).unwrap();
                fs::write(dir.join(name).join("disk.ext4"), b"a whole disk").unwrap();
            }
        };
        let left = || {
            let mut names: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.starts_with('.'))
                .collect();
            names.sort();
            names
        };
        let mut expected = live.to_vec();
        expected.sort();

        fill();
        assert_eq!(list(&home).unwrap().len(), 1);
        assert_eq!(left(), expected, "after list");

        fill();
        let made = create(&home, &dist, &CreateOptions::default()).unwrap();
        assert_eq!(left(), expected, "after create");

        fill();
        remove(&home, &SandboxId::parse(&made.id).unwrap(), false).unwrap();
        assert_eq!(left(), expected, "after remove");
        // The sandbox that was there all along was never touched.
        assert!(home.sandbox(&keep).disk().is_file());

        // A staging directory with no maker in its name goes once it is old.
        let old = dir.join(".new-sb_abcdefgn");
        let long_ago = SystemTime::now() - STALE_STAGING - Duration::from_secs(60);
        fs::File::open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        list(&home).unwrap();
        assert!(!old.exists());
    }

    #[test]
    fn the_disk_figure_counts_what_commands_left_on_the_host() {
        let (_tmp, home, dist) = fixture("store-usage");
        let id = new_sandbox(&home, &dist);
        let before = list(&home).unwrap()[0].disk_bytes;
        let paths = home.sandbox(&id);
        fs::write(paths.run_dir().join("console.log"), vec![b'c'; 400_000]).unwrap();
        fs::create_dir(paths.exec(1).dir()).unwrap();
        fs::write(paths.exec(1).stdout(), vec![b'o'; 600_000]).unwrap();
        let after = list(&home).unwrap()[0].disk_bytes;
        assert!(after >= before + 1_000_000, "{before} then {after}");
    }

    #[test]
    fn the_list_marks_the_current_sandbox_and_skips_other_directories() {
        let (_tmp, home, dist) = fixture("store-list");
        assert!(list(&home).unwrap().is_empty());

        let first = new_sandbox(&home, &dist);
        let second = new_sandbox(&home, &dist);
        fs::create_dir(home.sandboxes().join(".new-sb_abcdefgh")).unwrap();
        fs::create_dir(home.sandboxes().join("not-a-sandbox")).unwrap();

        let all = list(&home).unwrap();
        assert_eq!(all.len(), 2);
        let ids: Vec<&str> = all.iter().map(|i| i.meta.id.as_str()).collect();
        assert!(ids.contains(&first.as_str()) && ids.contains(&second.as_str()));
        for info in &all {
            assert_eq!(info.current, info.meta.id == second.as_str());
            assert_eq!(info.last_used, None);
            assert!(!info.running);
            assert_eq!(info.state, State::Stopped);
            assert_eq!(info.disk_size_bytes, b"template".len() as u64);
        }
        let json = serde_json::to_value(&all[0]).unwrap();
        assert!(
            json["id"].is_string() && json["disk_bytes"].is_u64(),
            "{json}"
        );
        assert_eq!(json["state"], "stopped");
        assert_eq!(json["commands"], 0);
    }

    #[test]
    fn a_meta_file_that_names_another_sandbox_is_refused() {
        let (_tmp, home, dist) = fixture("store-meta");
        let a = new_sandbox(&home, &dist);
        let b = new_sandbox(&home, &dist);
        fs::copy(home.sandbox(&a).meta(), home.sandbox(&b).meta()).unwrap();
        let err = format!("{:#}", load(&home, &b).unwrap_err());
        assert!(err.contains("not sb_"), "{err}");
    }
}
