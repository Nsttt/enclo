//! A stand-in for the machine, for the tests of the MCP server and its
//! tools: sandboxes that are names in a list, commands that do what a test
//! planned for them, and files that are a map.
//!
//! It implements `tools::Backend`, so every tool and every JSON-RPC method
//! runs against it and nothing is booted. A file transfer is not scripted:
//! its commands really are carried out, on the map of files, by
//! `transfer::guest`, so a write followed by a read is a true round trip
//! through the chunking and the base64.
//!
//! Like a real sandbox, one runs any number of commands at once. Its VM is
//! up from its first command until it is shut down, and the listing says
//! so.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::time::Instant;

use anyhow::{Result, bail};

use crate::error::{Code, coded, coded_retry};
use crate::exec::{EndedBy, ExecResult, Offsets, Progress, Request, Status};
use crate::id::{ALPHABET, Name, SandboxId};
use crate::ignore::Rules;
use crate::output::cap_middle;
use crate::push::{PushOptions, PushSummary};
use crate::store::{self, CreateOptions, Info, Meta, State};
use crate::tools::{Backend, Limits, PushJob};
use crate::transfer;
use crate::vm::Stopped;
use enclo_daemon::policy::Policy;

pub struct FakeExec {
    pub sandbox: String,
    pub number: u64,
    pub request: Request,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub result: Option<ExecResult>,
}

/// What the next command started by `run` does.
#[derive(Clone, Default)]
pub struct Plan {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// `None` leaves it running until the test finishes it.
    pub ends: Option<(Status, i32)>,
}

#[derive(Default)]
pub struct Inner {
    pub sandboxes: Vec<Meta>,
    /// The sandboxes whose VM is up.
    pub up: Vec<String>,
    pub execs: Vec<FakeExec>,
    pub plans: Vec<Plan>,
    pub files: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    /// Every exec a kill ended, as sandbox and number.
    pub killed: Vec<(String, u64)>,
    /// Every sandbox that was shut down.
    pub shut: Vec<String>,
    pub made: usize,
    /// How many starts to refuse first, the way a sandbox that is shutting
    /// down refuses: a conflict worth a retry.
    pub conflicts: usize,
    /// Set to make `create` fail the way a missing install does.
    pub not_installed: bool,
    /// Set to make a transfer never finish, a push included.
    pub hang_transfers: bool,
    /// The ends of pushes that never finish, kept so they stay open.
    pub hung_pushes: Vec<mpsc::Sender<Result<PushSummary>>>,
    /// `session.base`, as a name or an id.
    pub base: Option<String>,
    /// The sizes the environment or the config would set.
    pub session_sizes: (Option<u8>, Option<u32>),
    /// How many times prune ran.
    pub pruned: usize,
    /// Set to make `list` panic, as a bug in a tool would.
    pub explode: bool,
    /// What the command line's `current` would mean: the user's own
    /// sandbox. No tool may ever act on it by that word.
    pub current: Option<String>,
}

/// The machine the stand-in pretends to be: 8 cores and 16 GiB, so the most
/// a sandbox may have is 8 vCPUs and 8192 MiB, on whatever runs the tests.
pub const LIMITS: Limits = Limits {
    max_cpus: 8,
    max_memory_mib: 8192,
    default_cpus: store::DEFAULT_CPUS,
    default_memory_mib: store::DEFAULT_MEMORY_MIB,
};

#[derive(Default)]
pub struct Fake {
    pub inner: Mutex<Inner>,
    /// When set, `wait` blocks until the flag in it is raised.
    pub gate: Option<Arc<(Mutex<bool>, Condvar)>>,
    /// Run once by the next `kill`, after the exec is ended and before the
    /// call returns: the moment in which a call that waits on the same
    /// command sees it end.
    pub on_kill: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// When set, `prune` waits for a message on it before it does anything.
    pub prune_gate: Mutex<Option<Arc<Mutex<mpsc::Receiver<()>>>>>,
}

pub fn result(id: &str, exec: u64, status: Status, code: i32) -> ExecResult {
    let mut result = ExecResult::failed(id, exec, "the fake backend failed it", Code::Internal);
    result.status = status;
    result.exit_code = code;
    result.duration_ms = 1234;
    match status {
        Status::Failed | Status::NotRun => {}
        Status::Signaled => {
            result.error = None;
            result.error_code = None;
            result.signal = Some(code - 128);
        }
        Status::TimedOut => {
            result.error = None;
            result.error_code = None;
            result.timed_out = true;
            result.ended_by = Some(EndedBy::Timeout);
        }
        Status::SandboxStopped => {
            result.error = Some("the sandbox shut itself down".to_owned());
            result.error_code = Some(Code::Unavailable.as_str().to_owned());
        }
        Status::Exited => {
            result.error = None;
            result.error_code = None;
        }
    }
    result
}

impl Fake {
    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    /// Queues what the next commands started by `run` will do.
    pub fn plan(&self, stdout: &[u8], stderr: &[u8], ends: Option<(Status, i32)>) {
        self.lock().plans.push(Plan {
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
            ends,
        });
    }

    pub fn append(&self, sandbox: &str, exec: u64, stdout: &[u8]) {
        let mut inner = self.lock();
        let exec = inner.exec(sandbox, exec).unwrap();
        exec.stdout.extend_from_slice(stdout);
    }

    pub fn finish(&self, sandbox: &str, number: u64, status: Status, code: i32) {
        let mut inner = self.lock();
        inner.exec(sandbox, number).unwrap().result = Some(result(sandbox, number, status, code));
    }
}

impl Inner {
    pub fn exec(&mut self, sandbox: &str, number: u64) -> Option<&mut FakeExec> {
        self.execs
            .iter_mut()
            .find(|e| e.sandbox == sandbox && e.number == number)
    }

    fn has(&self, id: &str) -> bool {
        self.sandboxes.iter().any(|meta| meta.id == id)
    }

    /// The execs of a sandbox that have no result yet.
    pub fn running(&self, id: &str) -> Vec<u64> {
        self.execs
            .iter()
            .filter(|e| e.sandbox == id && e.result.is_none())
            .map(|e| e.number)
            .collect()
    }
}

impl Backend for Fake {
    fn create(&self, options: &CreateOptions) -> Result<Meta> {
        let mut inner = self.lock();
        if inner.not_installed {
            bail!("the enclo runtime is not installed. Run `make install`");
        }
        store::check_cpus_within(options.cpus.unwrap_or(store::DEFAULT_CPUS), LIMITS.max_cpus)?;
        store::check_memory_within(
            options.memory_mib.unwrap_or(store::DEFAULT_MEMORY_MIB),
            LIMITS.max_memory_mib,
        )?;
        if let Some(from) = &options.from
            && inner.up.iter().any(|up| up == from.as_str())
        {
            return Err(coded(
                Code::Conflict,
                format!("sandbox {from} is running, so its disk cannot be copied now"),
            ));
        }
        let letter = ALPHABET[inner.made % ALPHABET.len()] as char;
        inner.made += 1;
        let meta = Meta {
            id: format!("sb_aaaaaaa{letter}"),
            created: "2026-11-27T16:40:02Z".to_owned(),
            cpus: options.cpus.unwrap_or(store::DEFAULT_CPUS),
            memory_mib: options.memory_mib.unwrap_or(store::DEFAULT_MEMORY_MIB),
            network: options.policy != Some(Policy::None),
            policy: options.policy.map(|policy| policy.as_str().to_owned()),
            image: options.image_ref.clone(),
            root_image: None,
            image_env: Vec::new(),
            forked_from: options.from.as_ref().map(SandboxId::to_string),
            label: options.label.clone(),
            idle_timeout_secs: options.idle_timeout_secs,
            name: options.name.as_ref().map(|name| name.as_str().to_owned()),
        };
        if let Some(from) = &options.from {
            let copied = inner.files.get(from.as_str()).cloned().unwrap_or_default();
            inner.files.insert(meta.id.clone(), copied);
        }
        assert!(!options.make_current, "the server must not move `current`");
        inner.sandboxes.push(meta.clone());
        Ok(meta)
    }

    fn resolve_name(&self, name: &Name) -> Result<Option<SandboxId>> {
        let inner = self.lock();
        Ok(inner
            .sandboxes
            .iter()
            .find(|meta| meta.name.as_deref() == Some(name.as_str()))
            .map(|meta| SandboxId::parse(&meta.id).unwrap()))
    }

    fn session_options(&self) -> Result<CreateOptions> {
        let (base, (cpus, memory_mib)) = {
            let inner = self.lock();
            (inner.base.clone(), inner.session_sizes)
        };
        let from = match base {
            None => None,
            Some(base) => {
                let found = match SandboxId::parse(&base) {
                    Ok(id) => self.exists(&id)?.then_some(id),
                    Err(_) => self.resolve_name(&Name::parse(&base)?)?,
                };
                Some(found.ok_or_else(|| {
                    coded(
                        Code::NotFound,
                        format!(
                            "the session base {base:?} does not exist. Remove the setting with \
                             `enclo config unset session.base`"
                        ),
                    )
                })?)
            }
        };
        Ok(CreateOptions {
            cpus,
            memory_mib,
            from,
            label: Some("mcp".to_owned()),
            ..CreateOptions::default()
        })
    }

    fn prune(&self) -> Result<()> {
        // A test can hold the gate shut to see that nothing waits for it.
        let gate = self.prune_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            let _ = gate.lock().unwrap().recv();
        }
        self.lock().pruned += 1;
        Ok(())
    }

    fn exists(&self, id: &SandboxId) -> Result<bool> {
        Ok(self.lock().has(id.as_str()))
    }

    fn limits(&self) -> Limits {
        LIMITS
    }

    fn list(&self) -> Result<Vec<Info>> {
        let explode = self.lock().explode;
        assert!(!explode, "the fake backend was told to panic");
        let inner = self.lock();
        Ok(inner
            .sandboxes
            .iter()
            .map(|meta| {
                let up = inner.up.contains(&meta.id);
                Info {
                    meta: meta.clone(),
                    last_used: None,
                    disk_bytes: 4_718_592,
                    disk_size_bytes: 64 << 30,
                    running: up,
                    state: if up { State::Running } else { State::Stopped },
                    commands: inner.running(&meta.id).len(),
                    current: false,
                    active_secs: 0,
                }
            })
            .collect())
    }

    fn remove(&self, id: &SandboxId, force: bool) -> Result<()> {
        let mut inner = self.lock();
        let running = inner.running(id.as_str());
        if !running.is_empty() && !force {
            return Err(coded(
                Code::Conflict,
                format!("sandbox {id} is running a command. Wait, or pass --force to end it"),
            ));
        }
        inner.sandboxes.retain(|meta| meta.id != id.as_str());
        inner.files.remove(id.as_str());
        inner.up.retain(|up| up != id.as_str());
        Ok(())
    }

    fn start(&self, id: &SandboxId, request: &Request, _deadline: Instant) -> Result<u64> {
        request.check()?;
        let mut inner = self.lock();
        if !inner.has(id.as_str()) {
            bail!("sandbox {id} does not exist");
        }
        if inner.conflicts > 0 {
            inner.conflicts -= 1;
            return Err(coded_retry(
                Code::Conflict,
                format!("sandbox {id} is shutting down"),
            ));
        }
        if !inner.up.iter().any(|up| up == id.as_str()) {
            inner.up.push(id.to_string());
        }
        let number = 1 + inner
            .execs
            .iter()
            .filter(|e| e.sandbox == id.as_str())
            .count() as u64;
        let mut exec = FakeExec {
            sandbox: id.to_string(),
            number,
            request: request.clone(),
            stdout: Vec::new(),
            stderr: Vec::new(),
            result: None,
        };

        // A transfer is carried out on the map of files. Anything else
        // does what the test planned for it.
        let files = inner.files.entry(id.to_string()).or_default();
        let mut transfer = None;
        for command in &request.commands {
            match transfer::guest::run(files, &command.argv) {
                Some((0, stdout)) => {
                    exec.stdout.extend(stdout);
                    transfer = Some(0);
                }
                Some((status, _)) => {
                    transfer = Some(status);
                    break;
                }
                None => break,
            }
        }
        match transfer {
            Some(_) if inner.hang_transfers => {}
            Some(status) => {
                exec.result = Some(result(id.as_str(), number, Status::Exited, status));
            }
            None => {
                let plan = if inner.plans.is_empty() {
                    Plan {
                        stdout: format!("ran: {}\n", request.commands[0].argv[2]).into_bytes(),
                        stderr: Vec::new(),
                        ends: Some((Status::Exited, 0)),
                    }
                } else {
                    inner.plans.remove(0)
                };
                exec.stdout = plan.stdout;
                exec.stderr = plan.stderr;
                exec.result = plan
                    .ends
                    .map(|(status, code)| result(id.as_str(), number, status, code));
            }
        }
        inner.execs.push(exec);
        Ok(number)
    }

    fn wait(
        &self,
        id: &SandboxId,
        exec: u64,
        from: Offsets,
        _deadline: Instant,
        max_bytes: usize,
    ) -> Result<Progress> {
        if let Some(gate) = &self.gate {
            let (open, changed) = &**gate;
            let mut open = open.lock().unwrap();
            while !*open {
                open = changed.wait(open).unwrap();
            }
        }
        let mut inner = self.lock();
        let Some(exec) = inner.exec(id.as_str(), exec) else {
            bail!("sandbox {id} has no exec {exec}");
        };
        let window = |data: &[u8], from: u64| {
            let from = (from as usize).min(data.len());
            let mut window = cap_middle(&data[from..], max_bytes);
            window.end += from as u64;
            window
        };
        let stdout = window(&exec.stdout, from.stdout);
        let stderr = window(&exec.stderr, from.stderr);
        Ok(Progress {
            result: exec.result.clone(),
            next: Offsets {
                stdout: stdout.end,
                stderr: stderr.end,
            },
            stdout,
            stderr,
        })
    }

    fn kill(&self, id: &SandboxId, exec: Option<u64>) -> Result<Vec<u64>> {
        let mut inner = self.lock();
        let targets: Vec<u64> = match exec {
            Some(number) => inner
                .running(id.as_str())
                .into_iter()
                .filter(|n| *n == number)
                .collect(),
            None => inner.running(id.as_str()),
        };
        for number in &targets {
            let mut ended = result(id.as_str(), *number, Status::Signaled, 143);
            ended.ended_by = Some(EndedBy::Kill);
            inner.exec(id.as_str(), *number).unwrap().result = Some(ended);
            inner.killed.push((id.to_string(), *number));
        }
        drop(inner);
        if !targets.is_empty()
            && let Some(seen) = self.on_kill.lock().unwrap().take()
        {
            seen();
        }
        Ok(targets)
    }

    /// Packs the directory with the real code, ignore rules included, and
    /// unpacks the files into the sandbox's map under `dest`.
    fn push(
        &self,
        id: &SandboxId,
        dir: &Path,
        dest: Option<&str>,
        options: &PushOptions,
        _deadline: Instant,
    ) -> Result<PushJob> {
        let dest = dest.map_or_else(|| crate::push::default_dest(dir), str::to_owned);
        // As the sandbox's helper does, in the home of enclo's image.
        let dest = match dest.strip_prefix('~') {
            Some(rest) => format!("/home/user{rest}"),
            None => dest,
        };
        let mut rules = Rules::new(dir, &options.excludes, options.no_ignore);
        let mut writer = enclo_tar::Writer::new(Vec::new());
        let packed = enclo_tar::pack(
            dir,
            &mut |path, is_dir| !rules.is_ignored(path, is_dir),
            false,
            &mut writer,
        )?;
        let bytes = writer.finish()?;
        let mut inner = self.lock();
        if !inner.has(id.as_str()) {
            bail!("sandbox {id} does not exist");
        }
        if !inner.up.iter().any(|up| up == id.as_str()) {
            inner.up.push(id.to_string());
        }
        let number = 1 + inner
            .execs
            .iter()
            .filter(|e| e.sandbox == id.as_str())
            .count() as u64;
        let (done_tx, done) = mpsc::channel();
        let hang = inner.hang_transfers;
        let files = inner.files.entry(id.to_string()).or_default();
        let mut reader = enclo_tar::Reader::new(Cursor::new(bytes));
        let mut summary = PushSummary {
            dest: dest.clone(),
            exec: number,
            ignored: packed.ignored,
            ..PushSummary::default()
        };
        while let Some(entry) = reader.next()? {
            let mut data = Vec::new();
            reader.data().read_to_end(&mut data)?;
            match entry.kind {
                enclo_tar::Kind::File => {
                    let name = String::from_utf8_lossy(&entry.path);
                    files.insert(format!("{dest}/{name}"), data);
                    summary.files += 1;
                    summary.bytes += entry.size;
                }
                enclo_tar::Kind::Dir => summary.dirs += 1,
                enclo_tar::Kind::Symlink => summary.links += 1,
                _ => summary.skipped += 1,
            }
        }
        inner.execs.push(FakeExec {
            sandbox: id.to_string(),
            number,
            request: Request::one(crate::exec::CommandSpec::shell("tar-in")),
            stdout: Vec::new(),
            stderr: Vec::new(),
            result: (!hang).then(|| result(id.as_str(), number, Status::Exited, 0)),
        });
        if hang {
            inner.hung_pushes.push(done_tx);
        } else {
            let _ = done_tx.send(Ok(summary));
        }
        Ok(PushJob { exec: number, done })
    }

    fn shutdown(&self, id: &SandboxId) -> Result<Stopped> {
        let mut inner = self.lock();
        let was_running = inner.up.iter().any(|up| up == id.as_str());
        for number in inner.running(id.as_str()) {
            let mut ended = result(id.as_str(), number, Status::SandboxStopped, 125);
            ended.ended_by = Some(EndedBy::Shutdown);
            inner.exec(id.as_str(), number).unwrap().result = Some(ended);
        }
        inner.up.retain(|up| up != id.as_str());
        if was_running {
            inner.shut.push(id.to_string());
        }
        Ok(Stopped {
            was_running,
            clean: true,
            forced: false,
            detail: String::new(),
        })
    }
}
