//! [`Api`], the backend of the tools that is the daemon's `/v1`.
//!
//! Every tool call becomes one or a few requests to the local daemon, which
//! [`enclo_api::connect::local`] finds or starts. Nothing connects before
//! the first tool call: `initialize` and `tools/list` answer from what this
//! process knows, and [`Backend::limits`] reads only the machine and the
//! config file. The server resolves its daemon once, at its first call,
//! and keeps it; when that daemon has gone, by an idle exit, a crash or an
//! upgrade, the next call starts one again, which adopts the sandboxes.
//!
//! The old sessions' sandboxes are pruned once, in the background, after
//! the first connection, so a session that never calls a tool never wakes
//! a daemon.
//!
//! What this file leaves out: contexts other than the local one, which
//! arrive in milestone 2.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use enclo_api::client::Client;
use enclo_api::query::OutputQuery;
use enclo_api::types::{CreateSandbox, NetworkRequest, PruneRequest, Resources, StopSandbox};
use enclo_daemon::service::sandboxes::MADE_BY;
use enclo_daemon::{transfer, views};

use crate::error::{Code, code_of, coded};
use crate::exec::{Offsets, Progress, Request};
use crate::home::Home;
use crate::id::{Name, SandboxId};
use crate::push::{PushOptions, PushSummary};
use crate::store::{self, CreateOptions, Info, Meta};
use crate::tools::{Backend, LABEL, Limits, PushJob};
use crate::vm::Stopped;

/// How long a look for the exec of a push that has started goes on.
const PUSH_LOOK: Duration = Duration::from_millis(20);

/// The daemon of this machine, through its API.
#[derive(Clone)]
pub struct Api {
    inner: Arc<Inner>,
}

struct Inner {
    /// The program a daemon is started from: this one.
    program: PathBuf,
    client: Mutex<Option<Client>>,
    pruned: AtomicBool,
    /// The context, resolved at the first call and kept for the session:
    /// a server does not move to another host under its harness.
    context: std::sync::OnceLock<String>,
}

impl Api {
    /// The backend of `enclo mcp`, which starts daemons from `program`.
    pub fn new(program: PathBuf) -> Api {
        Api {
            inner: Arc::new(Inner {
                program,
                client: Mutex::new(None),
                pruned: AtomicBool::new(false),
                context: std::sync::OnceLock::new(),
            }),
        }
    }

    fn home() -> Result<Home> {
        Home::from_env()
    }

    /// The client, connected and with a daemon behind it. On a machine
    /// with no runtime installed it starts nothing and creates nothing, and
    /// the error names the fix.
    fn client(&self) -> Result<Client> {
        let mut held = self.inner.client.lock().unwrap_or_else(|p| p.into_inner());
        // A deployed host is not asked whether it answers before each
        // call: over SSH that would be a login for nothing, and the call
        // says so itself when it does not.
        if let Some(client) = held.as_ref()
            && (matches!(client.endpoint(), enclo_api::transport::Endpoint::Ssh(_))
                || client.open()?.is_some())
        {
            return Ok(client.clone());
        }
        let home = Api::home()?;
        let asked = self.inner.context.get().cloned();
        let resolved =
            enclo_api::context::Contexts::load(home.root())?.resolve(asked.as_deref())?;
        if resolved.remote.is_none() {
            crate::home::Dist::find(&home)?;
        }
        let (client, name) =
            enclo_api::connect::resolve(home.root(), &self.inner.program, Some(&resolved.name))?;
        let _ = self.inner.context.set(name);
        *held = Some(client.clone());
        drop(held);
        if !self.inner.pruned.swap(true, Ordering::SeqCst) {
            let api = self.clone();
            let _ = thread::Builder::new()
                .name("prune".to_owned())
                .spawn(move || {
                    if let Err(err) = api.prune_now() {
                        eprintln!("enclo mcp: pruning old session sandboxes: {err:#}");
                    }
                });
        }
        Ok(client)
    }

    fn prune_now(&self) -> Result<()> {
        let home = Api::home()?;
        let days = match crate::config::load(&home)?.prune_days {
            Some(0) => return Ok(()),
            Some(days) => days,
            None => crate::config::DEFAULT_PRUNE_DAYS,
        };
        self.client()?.prune(&PruneRequest {
            older_than_days: days,
            made_by: vec![LABEL.to_owned()],
            dry_run: false,
            limit: Some(20),
            keep: Vec::new(),
        })?;
        Ok(())
    }
}

/// The create request for `options`, with the sizes and idle timeout of
/// this process's environment when the options leave them out.
pub fn create_request(home: &Home, options: &CreateOptions) -> Result<CreateSandbox> {
    let set = |var: &str| std::env::var_os(var).is_some_and(|v| !v.is_empty());
    let cpus = match options.cpus {
        Some(cpus) => Some(cpus),
        None if set(store::CPUS_VAR) => Some(store::default_cpus(home)?),
        None => None,
    };
    let memory_mib = match options.memory_mib {
        Some(mib) => Some(mib),
        None if set(store::MEMORY_VAR) => Some(store::default_memory_mib(home)?),
        None => None,
    };
    let idle = match options.idle_timeout_secs {
        Some(secs) => Some(secs),
        None if set(crate::vm::IDLE_TIMEOUT_VAR) => {
            let text = std::env::var(crate::vm::IDLE_TIMEOUT_VAR).unwrap_or_default();
            Some(crate::units::parse_duration_secs(&text).map_err(|why| {
                coded(
                    Code::InvalidArgument,
                    format!("in {}: {why}", crate::vm::IDLE_TIMEOUT_VAR),
                )
            })?)
        }
        None => None,
    };
    Ok(CreateSandbox {
        resources: (cpus.is_some() || memory_mib.is_some()).then_some(Resources {
            cpus,
            memory_mib,
            disk_mib: None,
        }),
        image: options.image_ref.clone(),
        network: options.policy.map(|policy| NetworkRequest {
            policy: Some(policy.as_str().to_owned()),
        }),
        idle_timeout: idle.map(|secs| secs.to_string()),
        labels: options
            .label
            .iter()
            .map(|label| (MADE_BY.to_owned(), label.clone()))
            .collect(),
        name: options.name.as_ref().map(|name| name.as_str().to_owned()),
        from: options.from.as_ref().map(|id| id.as_str().to_owned()),
        ..CreateSandbox::default()
    })
}

impl Backend for Api {
    fn create(&self, options: &CreateOptions) -> Result<Meta> {
        let request = create_request(&Api::home()?, options)?;
        let sandbox = self.client()?.create(&request, true, false)?;
        Ok(views::meta_of(&sandbox))
    }

    fn exists(&self, id: &SandboxId) -> Result<bool> {
        Ok(self.client()?.find(id.as_str())?.is_some())
    }

    fn resolve_name(&self, name: &Name) -> Result<Option<SandboxId>> {
        match self.client()?.find(name.as_str())? {
            Some(sandbox) => Ok(Some(SandboxId::parse(&sandbox.id)?)),
            None => Ok(None),
        }
    }

    fn session_options(&self) -> Result<CreateOptions> {
        let home = Api::home()?;
        let config = crate::config::load(&home)?;
        let from = match &config.base {
            None => None,
            Some(base) => {
                let missing = || {
                    coded(
                        Code::NotFound,
                        format!(
                            "the session base {base:?}, which {} names, does not exist. Make \
                             it again, or remove the setting with `enclo config unset {}`",
                            crate::config::BASE,
                            crate::config::BASE
                        ),
                    )
                };
                let found = self.client()?.find(base)?.ok_or_else(missing)?;
                Some(SandboxId::parse(&found.id)?)
            }
        };
        let (cpus, memory_mib) = store::sizes_set(&home)?;
        Ok(CreateOptions {
            cpus,
            memory_mib,
            from,
            label: Some(LABEL.to_owned()),
            ..CreateOptions::default()
        })
    }

    fn prune(&self) -> Result<()> {
        // Done after the first connection: see the top of the file.
        Ok(())
    }

    fn limits(&self) -> Limits {
        crate::tools::machine_limits()
    }

    fn list(&self) -> Result<Vec<Info>> {
        // A machine where enclo never ran has none, and no daemon is
        // started to say so.
        if !Api::home()?.sandboxes().is_dir() {
            return Ok(Vec::new());
        }
        Ok(self
            .client()?
            .list()?
            .iter()
            .map(|sandbox| views::info_of(sandbox, None))
            .collect())
    }

    fn remove(&self, id: &SandboxId, force: bool) -> Result<()> {
        self.client()?.delete(id.as_str(), force)
    }

    fn start(&self, id: &SandboxId, request: &Request, _deadline: Instant) -> Result<u64> {
        let [command] = request.commands.as_slice() else {
            bail!("the daemon runs one command per exec, and this asked for several");
        };
        request.check()?;
        let exec = self
            .client()?
            .start_exec(id.as_str(), &views::start_of(command))?;
        Ok(exec.id)
    }

    fn wait(
        &self,
        id: &SandboxId,
        exec: u64,
        from: Offsets,
        deadline: Instant,
        max_bytes: usize,
    ) -> Result<Progress> {
        let client = self.client()?;
        let mut first = true;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            // A wait of more than a minute is a few requests in a row.
            let wait_ms = left.as_millis().min(60_000) as u64;
            let output = client.output(
                id.as_str(),
                exec,
                &OutputQuery {
                    stdout: Some(from.stdout),
                    stderr: Some(from.stderr),
                    wait_ms: Some(wait_ms),
                    max_bytes: Some(max_bytes as u64),
                    ends: Some(true),
                    until_exit: Some(true),
                },
            )?;
            let progress = views::progress_of(&output)?;
            if progress.result.is_some() || Instant::now() >= deadline || !first && wait_ms == 0 {
                return Ok(progress);
            }
            first = false;
        }
    }

    fn kill(&self, id: &SandboxId, exec: Option<u64>) -> Result<Vec<u64>> {
        let client = self.client()?;
        let numbers = match exec {
            Some(number) => vec![number],
            None => match client.execs(id.as_str(), true) {
                Ok(running) => running.iter().map(|e| e.id).collect(),
                Err(err) if code_of(&err) == Code::NotFound => return Err(err),
                Err(err) => return Err(err),
            },
        };
        let mut ended = Vec::new();
        for number in numbers {
            match client.signal(id.as_str(), number) {
                Ok(signalled) if signalled.ended => ended.push(number),
                Ok(_) => {}
                Err(err) if code_of(&err) == Code::NotFound && exec.is_some() => {}
                Err(err) => return Err(err),
            }
        }
        Ok(ended)
    }

    fn shutdown(&self, id: &SandboxId) -> Result<Stopped> {
        let stopped = self.client()?.stop(
            id.as_str(),
            &StopSandbox {
                grace_secs: Some(5),
                if_idle: false,
            },
        )?;
        Ok(views::stopped_of(&stopped))
    }

    fn push(
        &self,
        id: &SandboxId,
        dir: &Path,
        dest: Option<&str>,
        options: &PushOptions,
        deadline: Instant,
    ) -> Result<PushJob> {
        let client = self.client()?;
        let dir = std::fs::canonicalize(dir)
            .map_err(|e| coded(Code::NotFound, format!("{}: {e}", dir.display())))?;
        let dest = dest.map_or_else(|| crate::push::default_dest(&dir), str::to_owned);
        crate::push::check_transfer_path(&dest, "the destination")?;
        // What runs before the push, so the push's own exec can be told
        // from them once it starts.
        let before: HashSet<u64> = client
            .execs(id.as_str(), true)
            .map(|execs| execs.iter().map(|e| e.id).collect())
            .unwrap_or_default();
        let (done_tx, done) = mpsc::channel();
        {
            let (client, id, options, dest) =
                (client.clone(), id.clone(), options.clone(), dest.clone());
            thread::Builder::new()
                .name("push".to_owned())
                .spawn(move || {
                    let _ = done_tx.send(push(&client, &id, &dir, &dest, &options));
                })
                .map_err(|e| anyhow!("starting the push: {e}"))?;
        }
        // The push's exec is the one that starts running after it: found
        // quickly, or the push is over first and says which it was.
        loop {
            match done.recv_timeout(PUSH_LOOK) {
                Ok(outcome) => {
                    let summary = outcome?;
                    let (tx, rx) = mpsc::channel();
                    let exec = summary.exec;
                    let _ = tx.send(Ok(summary));
                    return Ok(PushJob { exec, done: rx });
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("the push ended before it started")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if let Ok(running) = client.execs(id.as_str(), true)
                && let Some(exec) = running
                    .iter()
                    .map(|e| e.id)
                    .filter(|n| !before.contains(n))
                    .max()
            {
                return Ok(PushJob { exec, done });
            }
            if Instant::now() >= deadline {
                // Still not started: the sandbox is slow to boot. The push
                // goes on, and the call says so as it would of any exec.
                bail!(
                    "the push to {dest} in sandbox {id} had not started when the call's time \
                     was up. It goes on, and `list` shows the sandbox"
                );
            }
        }
    }

    fn write_file(&self, id: &SandboxId, path: &str, content: &[u8]) -> Option<Result<u64>> {
        Some(
            self.client()
                .and_then(|client| client.write_file(id.as_str(), path, content))
                .map(|written| written.bytes),
        )
    }

    fn read_file(
        &self,
        id: &SandboxId,
        path: &str,
        max_bytes: u64,
    ) -> Option<Result<transfer::FileContent>> {
        Some((|| {
            let file = self.client()?.read_file(id.as_str(), path, max_bytes)?;
            Ok(transfer::FileContent {
                size: file.size,
                bytes: views::bytes_of(&file.data)?,
            })
        })())
    }
}

/// Packs `dir` and sends it to `dest`, the way `enclo push` does.
pub fn push(
    client: &Client,
    id: &SandboxId,
    dir: &Path,
    dest: &str,
    options: &PushOptions,
) -> Result<PushSummary> {
    let mut packed = None;
    let told = client.put_tar(id.as_str(), dest, &mut |sink| {
        packed = Some(crate::push::pack(dir, options, sink)?);
        Ok(())
    })?;
    let packed = packed.unwrap_or_default();
    Ok(PushSummary {
        // Where it landed, with `~` expanded by the sandbox.
        dest: told.path,
        exec: told.exec,
        files: told.files,
        dirs: told.dirs,
        links: told.links,
        bytes: told.bytes,
        ignored: packed.ignored,
        skipped: told.skipped + packed.skipped.len() as u64,
        host_skipped: packed.skipped,
        worktree: packed.worktree,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_create_names_what_was_asked_and_leaves_the_rest_to_the_daemon() {
        let tmp = crate::testing::TempDir::new("api-create");
        let home = Home::at(tmp.path());
        let request = create_request(
            &home,
            &CreateOptions {
                cpus: Some(1),
                memory_mib: Some(512),
                policy: Some(enclo_daemon::policy::Policy::None),
                from: Some(SandboxId::parse("sb_aaaaaaaa").unwrap()),
                label: Some(LABEL.to_owned()),
                idle_timeout_secs: Some(30),
                name: Some(Name::parse("dev").unwrap()),
                make_current: false,
                image: None,
                image_ref: Some("python:3.12".to_owned()),
            },
        )
        .unwrap();
        assert_eq!(request.image.as_deref(), Some("python:3.12"));
        assert_eq!(
            request.resources,
            Some(Resources {
                cpus: Some(1),
                memory_mib: Some(512),
                disk_mib: None
            })
        );
        assert_eq!(request.network.unwrap().policy.as_deref(), Some("none"));
        assert_eq!(request.labels[MADE_BY], "mcp");
        assert_eq!(request.idle_timeout.as_deref(), Some("30"));
        assert_eq!(
            (request.name.as_deref(), request.from.as_deref()),
            (Some("dev"), Some("sb_aaaaaaaa"))
        );
        // A copy keeps the network it had unless one is named.
        let copy = create_request(
            &home,
            &CreateOptions {
                cpus: Some(1),
                memory_mib: Some(512),
                idle_timeout_secs: Some(1),
                ..CreateOptions::default()
            },
        )
        .unwrap();
        assert!(copy.network.is_none() && copy.labels.is_empty() && copy.ttl.is_none());
    }
}
