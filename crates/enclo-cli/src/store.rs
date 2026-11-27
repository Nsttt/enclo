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
//! What this file leaves out: running anything. Commands are in `exec.rs`.
//! The store only asks the lock whether a command is running, and asks
//! `exec::stop` to end one when a removal is forced.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::clock;
use crate::exec;
use crate::files;
use crate::home::{Dist, Home, SandboxPaths};
use crate::id::SandboxId;
use crate::lock::{self, Lock};

pub const DEFAULT_CPUS: u8 = 2;
pub const DEFAULT_MEMORY_MIB: u32 = 2048;
/// Alpine boots in far less, but a shell and a package manager do not.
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

/// How long a forced removal waits for a stopped command to let go.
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
    /// Whether the guest gets a network device. With one, it reaches the
    /// public internet and nothing on the host or on private ranges.
    pub network: bool,
    /// The sandbox whose disk this one started as a copy of.
    pub forked_from: Option<String>,
    pub label: Option<String>,
}

/// What `create` is asked for. A field left as `None` takes its value from
/// the sandbox being forked, or the default when there is none.
#[derive(Clone, Debug, Default)]
pub struct CreateOptions {
    pub cpus: Option<u8>,
    pub memory_mib: Option<u32>,
    pub network: Option<bool>,
    /// Start from a copy of this sandbox's disk instead of an empty one.
    pub from: Option<SandboxId>,
    pub label: Option<String>,
    /// Whether `current` should mean the new sandbox from now on.
    pub make_current: bool,
}

/// One row of `enclo ls`.
#[derive(Clone, Debug, Serialize)]
pub struct Info {
    #[serde(flatten)]
    pub meta: Meta,
    /// When a command was last started in it. `None` if none ever was.
    pub last_used: Option<String>,
    /// Space the sandbox really takes on the host: its disk, which for a
    /// sparse or cloned file is far less than its size, and the output and
    /// logs of its commands.
    pub disk_bytes: u64,
    /// Whether a command is running in it now.
    pub running: bool,
    /// Whether `current` means this sandbox.
    pub current: bool,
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
        // SAFETY: sysconf takes no pointers.
        let (pages, page) = unsafe {
            (
                libc::sysconf(libc::_SC_PHYS_PAGES),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        if pages <= 0 || page <= 0 {
            // A machine that will not say. Eight times the default is more
            // than a harness needs and less than a mistake asks for.
            return DEFAULT_MEMORY_MIB * 8;
        }
        let mib = (pages as u64).saturating_mul(page as u64) / (1024 * 1024);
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
        bail!("a sandbox needs at least 1 vCPU");
    }
    if cpus > max {
        bail!(
            "a sandbox can have at most {max} vCPUs on this machine, one for each of its \
             cores, got {cpus}"
        );
    }
    Ok(cpus)
}

pub fn check_memory(memory_mib: u32) -> Result<u32> {
    check_memory_within(memory_mib, max_memory_mib())
}

/// The check with the machine's limit passed in.
pub fn check_memory_within(memory_mib: u32, max: u32) -> Result<u32> {
    if memory_mib < MIN_MEMORY_MIB {
        bail!("a sandbox needs at least {MIN_MEMORY_MIB} MiB of memory, got {memory_mib}");
    }
    if memory_mib > max {
        bail!(
            "a sandbox can have at most {max} MiB of memory on this machine, half of what it \
             has, got {memory_mib}"
        );
    }
    Ok(memory_mib)
}

/// The vCPUs of a new sandbox that asks for none: what `ENCLO_CPUS` says,
/// held to the same limits as `--cpus`, and without it the default, lowered
/// to fit a machine with fewer cores.
pub fn default_cpus() -> Result<u8> {
    default_cpus_from(env::var_os(CPUS_VAR).as_deref(), max_cpus())
}

/// The same for memory and `ENCLO_MEMORY_MIB`.
pub fn default_memory_mib() -> Result<u32> {
    default_memory_from(env::var_os(MEMORY_VAR).as_deref(), max_memory_mib())
}

/// [`default_cpus`] with the variable's value and the machine's limit passed
/// in.
fn default_cpus_from(value: Option<&OsStr>, max: u8) -> Result<u8> {
    match setting(CPUS_VAR, value, "a number of vCPUs")? {
        // Not lowered to fit, as the built-in default is. A number somebody
        // chose and the machine cannot give is refused, not quietly changed.
        Some(cpus) => check_cpus_within(cpus, max).with_context(|| format!("in {CPUS_VAR}")),
        None => Ok(DEFAULT_CPUS.min(max)),
    }
}

/// [`default_memory_mib`] with the variable's value and the machine's limit
/// passed in.
fn default_memory_from(value: Option<&OsStr>, max: u32) -> Result<u32> {
    match setting(MEMORY_VAR, value, "a size in MiB")? {
        Some(memory_mib) => {
            check_memory_within(memory_mib, max).with_context(|| format!("in {MEMORY_VAR}"))
        }
        None => Ok(DEFAULT_MEMORY_MIB.min(max)),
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
        Some(pid) => {
            // SAFETY: signal 0 sends nothing. It only asks whether the
            // process exists.
            let refused = unsafe { libc::kill(pid, 0) } != 0;
            refused && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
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

    // A fork copies the source's disk, so the source must not be running,
    // and must not start running until the copy is done. Holding its lock
    // gives both.
    let mut source = None;
    if let Some(from) = &options.from {
        // Read without this machine's limits: a sandbox that is too large
        // to run here can still be copied into one that is not.
        let meta = read_meta(home, from)?;
        let paths = home.sandbox(from);
        let held = Lock::acquire_within(&paths.lock(), lock::PATIENCE)
            .with_context(|| format!("locking sandbox {from}"))?
            .ok_or_else(|| {
                anyhow!(
                    "sandbox {from} is running another command, so its disk cannot be \
                     copied. Wait for the command to finish and try again"
                )
            })?;
        source = Some((meta, paths, held));
    }
    let inherited = source.as_ref().map(|(meta, _, _)| meta);

    // What was asked for, or inherited, is checked against the machine and
    // refused when it does not fit. Only a sandbox that has neither takes
    // the default, so a copy keeps the size of its source whatever the
    // environment says, and a bad variable stops only the calls that read it.
    let cpus = match options.cpus.or(inherited.map(|m| m.cpus)) {
        Some(cpus) => check_cpus(cpus)?,
        None => default_cpus()?,
    };
    let memory_mib = match options.memory_mib.or(inherited.map(|m| m.memory_mib)) {
        Some(memory_mib) => check_memory(memory_mib)?,
        None => default_memory_mib()?,
    };
    let network = options
        .network
        .or(inherited.map(|m| m.network))
        .unwrap_or(true);

    let id = unused_id(home)?;
    let meta = Meta {
        id: id.to_string(),
        created: clock::rfc3339(clock::now_unix_ms() / 1000),
        cpus,
        memory_mib,
        network,
        forked_from: options.from.as_ref().map(SandboxId::to_string),
        label: options.label.clone(),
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
        let disk = match &source {
            Some((_, paths, _)) => paths.disk(),
            None => dist.template.clone(),
        };
        clone_disk(&disk, &staging.disk())?;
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
            fs::set_permissions(to, fs::Permissions::from_mode(0o600))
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
        .ok_or_else(|| anyhow!("sandbox {id} does not exist. `enclo ls` lists the ones that do"))?;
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
/// exists: either an id, or `current`.
pub fn resolve(home: &Home, text: &str) -> Result<SandboxId> {
    let id = if text == CURRENT {
        current(home)?
            .ok_or_else(|| anyhow!("there is no current sandbox. Create one with `enclo new`"))?
    } else {
        SandboxId::parse(text)?
    };
    if !home.sandbox(&id).meta().is_file() {
        if text == CURRENT {
            bail!("the current sandbox {id} no longer exists. Create one with `enclo new`");
        }
        bail!("sandbox {id} does not exist. `enclo ls` lists the ones that do");
    }
    Ok(id)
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
        let disk_bytes = fs::metadata(paths.disk())
            .map(|m| m.blocks() * 512)
            .unwrap_or(0)
            + files::allocated_bytes(&paths.run_dir())
            + files::allocated_bytes(&paths.execs());
        let running = Lock::is_held(&paths.lock()).unwrap_or(false);
        all.push(Info {
            last_used: last_used(&paths),
            disk_bytes,
            running,
            current: current.as_ref() == Some(&id),
            meta,
        });
    }
    all.sort_by(|a, b| (&a.meta.created, &a.meta.id).cmp(&(&b.meta.created, &b.meta.id)));
    Ok(all)
}

/// When the newest command was started, from the age of its directory.
fn last_used(paths: &SandboxPaths) -> Option<String> {
    let newest = exec::numbers(paths).ok()?.into_iter().max()?;
    let modified = fs::metadata(paths.exec(newest).spec())
        .ok()?
        .modified()
        .ok()?;
    let secs = modified.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(clock::rfc3339(secs))
}

/// Removes a sandbox and everything in it. A sandbox that is running a
/// command is refused, unless `force` is set, in which case the command is
/// stopped first.
pub fn remove(home: &Home, id: &SandboxId, force: bool) -> Result<()> {
    let paths = home.sandbox(id);
    sweep(home);
    if !paths.dir().is_dir() {
        bail!("sandbox {id} does not exist. `enclo ls` lists the ones that do");
    }

    let lock_path = paths.lock();
    let take = |patience| {
        Lock::acquire_within(&lock_path, patience).with_context(|| format!("locking sandbox {id}"))
    };
    // A directory with no lock file is the wreck of a sandbox, left by a
    // removal that was interrupted or by hand. Nothing can be running on
    // it, since every command starts by taking that lock.
    let held = if !lock_path.exists() {
        None
    } else {
        Some(match take(lock::PATIENCE)? {
            Some(held) => held,
            None if !force => bail!(
                "sandbox {id} is running a command. Wait for it to finish, or pass --force \
                 to stop it and remove the sandbox"
            ),
            None => {
                exec::stop(home, id)?;
                take(STOP_WAIT)?.ok_or_else(|| {
                    anyhow!(
                        "sandbox {id} is still running {}s after its command was stopped",
                        STOP_WAIT.as_secs()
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
    fs::rename(paths.dir(), &trash).with_context(|| format!("removing sandbox {id}"))?;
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
    use crate::testing::TempDir;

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

    #[test]
    fn a_new_sandbox_has_the_layout_and_the_defaults() {
        let (_tmp, home, dist) = fixture("store-create");
        let meta = create(&home, &dist, &CreateOptions::default()).unwrap();
        let id = SandboxId::parse(&meta.id).unwrap();
        // Whatever ENCLO_CPUS and ENCLO_MEMORY_MIB say where the tests run.
        // What the defaults are without them is a test of its own below.
        assert_eq!(
            (meta.cpus, meta.memory_mib, meta.network),
            (default_cpus().unwrap(), default_memory_mib().unwrap(), true)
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
            network: Some(false),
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

    #[test]
    fn a_running_sandbox_cannot_be_forked_or_removed() {
        let (_tmp, home, dist) = fixture("store-busy");
        let id = new_sandbox(&home, &dist);
        // Holding the lock is what running a command looks like.
        let held = Lock::try_acquire(&home.sandbox(&id).lock())
            .unwrap()
            .unwrap();

        let fork = CreateOptions {
            from: Some(id.clone()),
            ..CreateOptions::default()
        };
        let err = format!("{:#}", create(&home, &dist, &fork).unwrap_err());
        assert!(err.contains("running another command"), "{err}");

        let err = format!("{:#}", remove(&home, &id, false).unwrap_err());
        assert!(err.contains("--force"), "{err}");
        assert!(list(&home).unwrap()[0].running);

        drop(held);
        assert!(!list(&home).unwrap()[0].running);
        remove(&home, &id, false).unwrap();
        assert!(list(&home).unwrap().is_empty());
        let err = format!("{:#}", remove(&home, &id, false).unwrap_err());
        assert!(err.contains("does not exist"), "{err}");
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
            assert_eq!(default_cpus_from(unset, 8).unwrap(), DEFAULT_CPUS);
            assert_eq!(
                default_memory_from(unset, 8192).unwrap(),
                DEFAULT_MEMORY_MIB
            );
        }
        assert_eq!((DEFAULT_CPUS, DEFAULT_MEMORY_MIB), (2, 2048));
        // The built-in defaults are lowered to fit a small machine.
        assert_eq!(default_cpus_from(None, 1).unwrap(), 1);
        assert_eq!(default_memory_from(None, 1024).unwrap(), 1024);

        assert_eq!(default_cpus_from(value("4"), 8).unwrap(), 4);
        assert_eq!(default_memory_from(value("1024"), 8192).unwrap(), 1024);
        // The limits themselves are allowed, as they are for the flags.
        assert_eq!(default_cpus_from(value("8"), 8).unwrap(), 8);
        assert_eq!(default_memory_from(value("128"), 8192).unwrap(), 128);
        assert_eq!(default_memory_from(value("8192"), 8192).unwrap(), 8192);
    }

    #[test]
    fn a_bad_size_in_the_environment_is_refused_by_name() {
        let refused = |outcome: Result<u32>| format!("{:#}", outcome.unwrap_err());
        let cpus = |text: &'static str| default_cpus_from(Some(OsStr::new(text)), 8).map(u32::from);
        let memory = |text: &'static str| default_memory_from(Some(OsStr::new(text)), 8192);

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
        }
        let json = serde_json::to_value(&all[0]).unwrap();
        assert!(
            json["id"].is_string() && json["disk_bytes"].is_u64(),
            "{json}"
        );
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
