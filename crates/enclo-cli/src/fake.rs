//! A stand-in for the machine, for the tests of the MCP server and its
//! tools: sandboxes that are names in a list, commands that do what a test
//! planned for them, and files that are a map.
//!
//! It implements `tools::Backend`, so every tool and every JSON-RPC method
//! runs against it and nothing is booted. A file transfer is not scripted:
//! its commands really are carried out, on the map of files, by
//! `transfer::guest`, so a write followed by a read is a true round trip
//! through the chunking and the base64.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{Result, bail};

use crate::exec::{Busy, ExecResult, Offsets, Progress, Request, Status};
use crate::id::{ALPHABET, SandboxId};
use crate::output::cap_middle;
use crate::store::{self, CreateOptions, Info, Meta};
use crate::tools::{Backend, Limits};
use crate::transfer;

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
    pub busy: Vec<String>,
    pub execs: Vec<FakeExec>,
    pub plans: Vec<Plan>,
    pub files: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    pub stopped: Vec<String>,
    pub made: usize,
    /// Set to make `create` fail the way a missing install does.
    pub not_installed: bool,
    /// Set to make a transfer never finish.
    pub hang_transfers: bool,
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
    /// Run once by the next `stop`, after the command is ended and before
    /// the call returns: the moment in which a call that waits on the same
    /// command sees it end.
    pub on_stop: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

pub fn result(id: &str, exec: u64, status: Status, code: i32) -> ExecResult {
    let id = SandboxId::parse(id).unwrap();
    let mut result = ExecResult::failed(&id, exec, "the fake backend failed it");
    result.status = status;
    result.exit_code = code;
    result.duration_ms = 1234;
    match status {
        Status::Failed | Status::NotRun => {}
        Status::Signaled => {
            result.error = None;
            result.signal = Some(code - 128);
        }
        Status::TimedOut => {
            result.error = None;
            result.timed_out = true;
        }
        Status::SandboxStopped => {
            result.error = Some("the sandbox shut itself down".to_owned());
        }
        Status::Exited => result.error = None,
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
        let letter = ALPHABET[inner.made % ALPHABET.len()] as char;
        inner.made += 1;
        let meta = Meta {
            id: format!("sb_aaaaaaa{letter}"),
            created: "2026-11-27T16:40:02Z".to_owned(),
            cpus: options.cpus.unwrap_or(store::DEFAULT_CPUS),
            memory_mib: options.memory_mib.unwrap_or(store::DEFAULT_MEMORY_MIB),
            network: options.network.unwrap_or(true),
            forked_from: options.from.as_ref().map(SandboxId::to_string),
            label: options.label.clone(),
        };
        if let Some(from) = &options.from {
            let copied = inner.files.get(from.as_str()).cloned().unwrap_or_default();
            inner.files.insert(meta.id.clone(), copied);
        }
        assert!(!options.make_current, "the server must not move `current`");
        inner.sandboxes.push(meta.clone());
        Ok(meta)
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
            .map(|meta| Info {
                meta: meta.clone(),
                last_used: None,
                disk_bytes: 4_718_592,
                running: inner.busy.contains(&meta.id),
                current: false,
            })
            .collect())
    }

    fn remove(&self, id: &SandboxId, force: bool) -> Result<()> {
        let mut inner = self.lock();
        if inner.busy.iter().any(|b| b == id.as_str()) && !force {
            bail!("sandbox {id} is running a command. Wait, or pass --force to stop it");
        }
        inner.sandboxes.retain(|meta| meta.id != id.as_str());
        inner.files.remove(id.as_str());
        Ok(())
    }

    fn start(&self, id: &SandboxId, request: &Request) -> Result<u64> {
        request.check()?;
        let mut inner = self.lock();
        if !inner.has(id.as_str()) {
            bail!("sandbox {id} does not exist");
        }
        if inner.busy.iter().any(|b| b == id.as_str()) {
            return Err(Busy { id: id.clone() }.into());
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

    fn stop(&self, id: &SandboxId) -> Result<bool> {
        let mut inner = self.lock();
        // A transfer that hangs is the one case with no `busy` entry.
        let running = inner.busy.iter().any(|b| b == id.as_str()) || inner.hang_transfers;
        if !running {
            return Ok(false);
        }
        inner.stopped.push(id.to_string());
        inner.busy.retain(|b| b != id.as_str());
        drop(inner);
        if let Some(seen) = self.on_stop.lock().unwrap().take() {
            seen();
        }
        Ok(true)
    }
}
