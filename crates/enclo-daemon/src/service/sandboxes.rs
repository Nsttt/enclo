//! Sandboxes: create, list, get, remove, stop, start, change, prune.
//!
//! A sandbox is the directory `store` makes, as it was for the interim
//! command, and a row in `state.db` beside it. The row holds what the
//! directory does not: the labels, the time to live and its deadline, the
//! image and policy, and the last state the daemon saw with its reason.
//!
//! A time to live counts wall time from creation. A sandbox with no name
//! that asks for none gets [`DEFAULT_TTL_SECS`]; one with a name gets none,
//! since a name is how a person says a sandbox is meant to stay, the form
//! the design's `persistent` flag has today. The deadline is written to
//! the sandbox's `expires` file as well, which goes into the supervisor's
//! spec when it boots, and a change reaches a running supervisor as one
//! `deadline` request. So the sandbox stops on time whether or not a daemon
//! runs.
//!
//! Booting is admitted against the host's capacity first: see
//! `capacity.rs`. A command sent to a stopped sandbox boots it too, through
//! [`admit`] in `execs.rs`.
//!
//! What this file leaves out: pause and resume, which the VMM cannot do,
//! secrets and volumes, which arrive in later milestones, and every image
//! and policy but the ones `images.rs` and `policy.rs` know.

use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::{Context, Result};
use enclo_api::types::{
    CreateSandbox, KeptSandbox, NetworkInfo, PatchSandbox, PruneReport, PruneRequest,
    PrunedSandbox, ResourcesInfo, Sandbox, SandboxState, StopSandbox, Stopped,
};
use enclo_ctl::{Reason, Request as CtlRequest};
use enclo_store::SandboxRow;
use serde_json::{Value, json};

use super::{Daemon, VERSION, now_secs, rfc3339};
use crate::capacity::{Reserved, Size};
use crate::error::{Code, coded};
use crate::home::{Dist, SandboxPaths};
use crate::id::{Name, SandboxId};
use crate::store::{self, CreateOptions, Info, Meta, State};
use crate::{files, images, policy, units, vm};

/// The time to live of a sandbox with no name that asks for none: a day.
pub const DEFAULT_TTL_SECS: u64 = 24 * 60 * 60;
/// The label that says which tool made a sandbox: `mcp`, `run` or `doctor`.
/// It is fixed at creation, since prune goes by it.
pub const MADE_BY: &str = "made-by";
/// The `made-by` of a sandbox the MCP server makes, which never gets the
/// network policy `open`.
pub const MCP: &str = "mcp";

/// A sandbox by id or name, with the store's words for one that is not
/// there. `current` is the client's, and means nothing here.
pub fn resolve(d: &Daemon, text: &str) -> Result<SandboxId> {
    if text == store::CURRENT {
        return Err(coded(
            Code::InvalidArgument,
            "`current` is a word of the command line, which resolves it before it asks. Name a \
             sandbox by its id or its name",
        ));
    }
    store::resolve(&d.home, text)
}

/// A duration of the API, `0` meaning none.
fn duration(text: &str, what: &str) -> Result<u64> {
    units::parse_duration_secs(text)
        .map_err(|why| coded(Code::InvalidArgument, format!("`{what}`: {why}")))
}

/// What a row's `spec` holds.
fn spec(labels: &BTreeMap<String, String>, ttl_secs: Option<u64>, image: &str) -> Value {
    json!({ "labels": labels, "ttl_secs": ttl_secs, "image": image })
}

fn labels_of(row: Option<&SandboxRow>, meta: &Meta) -> BTreeMap<String, String> {
    match row.and_then(|row| row.spec.get("labels")) {
        Some(labels) => serde_json::from_value(labels.clone()).unwrap_or_default(),
        None => meta
            .label
            .iter()
            .map(|label| (MADE_BY.to_owned(), label.clone()))
            .collect(),
    }
}

fn ttl_of(row: &SandboxRow) -> Option<u64> {
    row.spec.get("ttl_secs").and_then(Value::as_u64)
}

/// The row of a sandbox the daemon finds and has none for: one the interim
/// command made, or one made while no daemon ran. Its time to live counts
/// from now, so an upgrade does not remove old sandboxes at once.
pub fn adopted_row(meta: &Meta, state: &str, now: i64) -> SandboxRow {
    let labels = labels_of(None, meta);
    let ttl = meta.name.is_none().then_some(DEFAULT_TTL_SECS);
    let created_at = parse_rfc3339(&meta.created).unwrap_or(now);
    SandboxRow {
        id: meta.id.clone(),
        name: meta.name.clone(),
        state: state.to_owned(),
        reason: None,
        spec: spec(&labels, ttl, &images::row_of(meta).1),
        image_id: images::row_of(meta).0,
        policy_id: policy::id_of(meta.policy()).to_owned(),
        shim_version: None,
        expires_at: ttl.map(|ttl| now + ttl as i64),
        created_at,
        state_changed_at: now,
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ` as Unix seconds.
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[10] != b'T' {
        return None;
    }
    let num = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let (y, m, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hh, mm, ss) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    // Days from the civil date, after Howard Hinnant's algorithm.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// Writes or removes the `expires` file the supervisor reads at boot.
fn write_deadline(paths: &SandboxPaths, expires_at: Option<i64>) -> Result<()> {
    let path = paths.expires();
    match expires_at {
        Some(at) => files::write_atomic(&path, format!("{at}\n").as_bytes())
            .with_context(|| format!("writing {}", path.display())),
        None => match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("removing {}", path.display()))
            }
            _ => Ok(()),
        },
    }
}

/// The API's state of a sandbox, from what runs and what the row says.
pub fn state_of(live: State, row: Option<&str>) -> SandboxState {
    match (live, row) {
        (State::Starting, _) => SandboxState::Starting,
        (State::Running, _) => SandboxState::Running,
        (State::Stopping, _) => SandboxState::Stopping,
        (_, Some("creating")) => SandboxState::Creating,
        (_, Some("removing")) => SandboxState::Removing,
        (State::Busy, _) => SandboxState::Busy,
        (State::Stopped, Some("failed")) => SandboxState::Failed,
        (State::Stopped, _) => SandboxState::Stopped,
    }
}

/// The API's view of one sandbox.
pub fn view(d: &Daemon, info: &Info, row: Option<&SandboxRow>) -> Sandbox {
    let meta = &info.meta;
    let state = state_of(info.state, row.map(|r| r.state.as_str()));
    let reason = match state {
        SandboxState::Failed | SandboxState::Stopped => row.and_then(|r| r.reason.clone()),
        _ => None,
    };
    Sandbox {
        id: meta.id.clone(),
        name: meta.name.clone(),
        state,
        reason,
        // The sandbox's own record says what it boots. The row only says
        // it for a sandbox made before images existed.
        image: images::row_of(meta).1,
        network: NetworkInfo {
            policy: meta.policy().as_str().to_owned(),
        },
        resources: ResourcesInfo {
            cpus: meta.cpus,
            memory_mib: meta.memory_mib,
            disk_mib: info.disk_size_bytes / (1024 * 1024),
        },
        labels: labels_of(row, meta),
        created_at: meta.created.clone(),
        last_used_at: info.last_used.clone(),
        ttl_secs: row.and_then(ttl_of),
        expires_at: row.and_then(|r| r.expires_at).map(rfc3339),
        idle_timeout_secs: vm::idle_timeout_secs(&d.home, meta)
            .unwrap_or(vm::DEFAULT_IDLE_TIMEOUT_SECS),
        forked_from: meta.forked_from.clone(),
        running_execs: info.commands as u64,
        disk_bytes: info.disk_bytes,
        shim_version: match state {
            SandboxState::Running | SandboxState::Starting | SandboxState::Stopping => {
                row.and_then(|r| r.shim_version.clone())
            }
            _ => None,
        },
    }
}

/// Every sandbox, oldest first.
pub fn list(d: &Daemon) -> Result<Vec<Sandbox>> {
    let infos = store::list(&d.home)?;
    let rows = d.db().sandboxes()?;
    Ok(infos
        .iter()
        .map(|info| view(d, info, rows.iter().find(|r| r.id == info.meta.id)))
        .collect())
}

/// One sandbox.
pub fn get(d: &Daemon, id: &SandboxId) -> Result<Sandbox> {
    let info = info(d, id)?;
    let row = d.db().sandbox(id.as_str())?;
    Ok(view(d, &info, row.as_ref()))
}

fn info(d: &Daemon, id: &SandboxId) -> Result<Info> {
    store::list(&d.home)?
        .into_iter()
        .find(|info| info.meta.id == id.as_str())
        .ok_or_else(|| {
            coded(
                Code::NotFound,
                format!("sandbox {id} does not exist. `enclo ls` lists the ones that do"),
            )
        })
}

/// Refuses what a create asks for and this daemon cannot honour.
fn refuse_unsupported(request: &CreateSandbox, dist: &Dist) -> Result<()> {
    if !request.secrets.is_empty() {
        return Err(coded(
            Code::NotSupported,
            "`secrets` are not supported yet: a sandbox cannot be given one",
        ));
    }
    if !request.volumes.is_empty() {
        return Err(coded(
            Code::NotSupported,
            "`volumes` are not supported yet: copy files in with the files API",
        ));
    }
    if let Some(disk_mib) = request.resources.as_ref().and_then(|r| r.disk_mib) {
        let size = disk_mib_of(dist);
        if disk_mib != size {
            return Err(coded(
                Code::NotSupported,
                format!(
                    "a sandbox's disk has one size here, {size} MiB, and {disk_mib} was asked \
                     for. Leave `disk_mib` out"
                ),
            ));
        }
    }
    Ok(())
}

/// The one size of a new sandbox's disk.
pub fn disk_mib_of(dist: &Dist) -> u64 {
    std::fs::metadata(&dist.template).map_or(0, |m| m.len() / (1024 * 1024))
}

/// Creates a sandbox, and boots it when `start` is set.
pub fn create(d: &Daemon, request: &CreateSandbox, start: bool) -> Result<Sandbox> {
    let dist = Dist::find(&d.home)?;
    refuse_unsupported(request, &dist)?;
    let image = images::resolve(d, request.image.as_deref())?;
    let named_policy = request
        .network
        .as_ref()
        .and_then(|n| n.policy.as_deref())
        .map(policy::parse)
        .transpose()?;
    let resources = request.resources.clone().unwrap_or_default();
    let ttl = request
        .ttl
        .as_deref()
        .map(|text| duration(text, "ttl"))
        .transpose()?;
    let idle = request
        .idle_timeout
        .as_deref()
        .map(|text| duration(text, "idle_timeout"))
        .transpose()?;
    let name = request
        .name
        .as_deref()
        .map(Name::parse)
        .transpose()
        .map_err(|e| coded(Code::InvalidArgument, format!("{e:#}")))?;
    let from = request.from.as_deref().map(|t| resolve(d, t)).transpose()?;
    // A copy keeps its source's policy unless the request names one, and
    // either way the policy is checked, so a copy of an `open` sandbox is
    // refused where `open` is.
    let wanted = match (named_policy, &from) {
        (Some(policy), _) => Some(policy),
        (None, Some(from)) => Some(store::load(&d.home, from)?.policy()),
        (None, None) => None,
    };
    let requester = if request.labels.get(MADE_BY).map(String::as_str) == Some(MCP) {
        policy::Requester::Mcp
    } else {
        policy::Requester::Client
    };
    let open_enabled = crate::config::load(&d.home)?.open_enabled();
    let policy = policy::admit(wanted, open_enabled, requester)?;
    let options = CreateOptions {
        cpus: resources.cpus,
        memory_mib: resources.memory_mib,
        policy: Some(policy),
        image,
        image_ref: None,
        from,
        label: request.labels.get(MADE_BY).cloned(),
        idle_timeout_secs: idle,
        name,
        make_current: false,
    };
    let id = {
        let _changing = d.changing.read().unwrap_or_else(|p| p.into_inner());
        let meta = store::create(&d.home, &dist, &options)?;
        let id = SandboxId::parse(&meta.id)?;
        let now = now_secs();
        let ttl_secs = match ttl {
            Some(0) => None,
            Some(secs) => Some(secs),
            None if meta.name.is_some() => None,
            None => Some(DEFAULT_TTL_SECS),
        };
        let expires_at = ttl_secs.map(|ttl| now + ttl as i64);
        let row = SandboxRow {
            id: meta.id.clone(),
            name: meta.name.clone(),
            state: "stopped".to_owned(),
            reason: None,
            spec: spec(&request.labels, ttl_secs, &images::row_of(&meta).1),
            image_id: images::row_of(&meta).0,
            policy_id: policy::id_of(meta.policy()).to_owned(),
            shim_version: None,
            expires_at,
            created_at: now,
            state_changed_at: now,
        };
        write_deadline(&d.home.sandbox(&id), expires_at)?;
        d.db().insert_sandbox(&row)?;
        d.event(
            "sandbox.created",
            Some(id.as_str()),
            json!({"name": meta.name, "from": meta.forked_from, "labels": request.labels}),
        );
        id
    };
    if start {
        boot(d, &id)?;
    }
    get(d, &id)
}

/// What a sandbox's VM holds when it runs.
fn size_of(meta: &Meta) -> Size {
    Size {
        cpus: u32::from(meta.cpus),
        memory_mib: u64::from(meta.memory_mib),
    }
}

/// Admits a boot of `id` when it is stopped. `Ok(None)` when it is up, or
/// on its way up or down, and holds nothing new.
pub fn admit<'a>(d: &'a Daemon, id: &SandboxId) -> Result<Option<Reserved<'a>>> {
    if !matches!(vm::state(&d.home, id)?, vm::View::Stopped) {
        return Ok(None);
    }
    let infos = store::list(&d.home)?;
    let Some(this) = infos.iter().find(|info| info.meta.id == id.as_str()) else {
        return Ok(None);
    };
    let running = infos
        .iter()
        .filter(|info| info.meta.id != id.as_str() && info.state != State::Stopped)
        .fold(Size::default(), |sum, info| sum + size_of(&info.meta));
    d.admission
        .admit(&d.budget, id.as_str(), size_of(&this.meta), running)
        .map(Some)
}

/// Records that the daemon booted a VM for `id`.
pub fn booted(d: &Daemon, id: &SandboxId) {
    let db = d.db();
    let moved = db.set_state(id.as_str(), &[], "running", None, now_secs());
    let _ = db.set_shim_version(id.as_str(), VERSION);
    drop(db);
    if moved.unwrap_or(false) {
        d.event("sandbox.started", Some(id.as_str()), json!({}));
    }
}

/// Boots a stopped or failed sandbox and waits for its agent.
pub fn boot(d: &Daemon, id: &SandboxId) -> Result<()> {
    let dist = Dist::find(&d.home)?;
    let reserved = admit(d, id)?;
    let _ = d.db().set_state(
        id.as_str(),
        &["stopped", "failed", "creating"],
        "starting",
        None,
        now_secs(),
    );
    let called = vm::call(
        &d.home,
        id,
        &CtlRequest::Status {},
        vm::Start::IfStopped(&dist),
        Instant::now() + vm::START_WAIT,
    );
    // The supervisor answers while the guest boots, so the boot is over
    // when the VM says it serves.
    let called = called.and_then(|_| wait_running(d, id));
    drop(reserved);
    match called {
        Ok(()) => {
            booted(d, id);
            Ok(())
        }
        Err(err) => {
            super::reconcile::observe(d, id);
            Err(err)
        }
    }
}

/// Waits until the VM of `id` serves, or has gone down.
fn wait_running(d: &Daemon, id: &SandboxId) -> Result<()> {
    let deadline = Instant::now() + vm::START_WAIT;
    loop {
        match vm::state(&d.home, id)? {
            vm::View::Running { .. } => return Ok(()),
            vm::View::Stopped => {
                let why = vm::read_last(&d.home.sandbox(id))
                    .map(|last| format!(": {}", last.detail))
                    .unwrap_or_default();
                return Err(coded(
                    Code::Unavailable,
                    format!("sandbox {id} did not boot{why}"),
                ));
            }
            _ if Instant::now() >= deadline => {
                return Err(coded(
                    Code::Unavailable,
                    format!(
                        "sandbox {id} did not finish booting in {}s",
                        vm::START_WAIT.as_secs()
                    ),
                ));
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
}

/// Removes a sandbox and its disk. One running commands is refused unless
/// `force` is set.
pub fn remove(d: &Daemon, id: &SandboxId, force: bool) -> Result<()> {
    let _changing = d.changing.read().unwrap_or_else(|p| p.into_inner());
    let before = d.db().sandbox(id.as_str())?;
    let _ = d
        .db()
        .set_state(id.as_str(), &[], "removing", None, now_secs());
    match store::remove(&d.home, id, force) {
        Ok(()) => {
            d.db().delete_sandbox(id.as_str())?;
            d.event(
                "sandbox.removed",
                Some(id.as_str()),
                json!({"force": force}),
            );
            Ok(())
        }
        Err(err) => {
            if let Some(before) = before {
                let _ = d.db().set_state(
                    id.as_str(),
                    &["removing"],
                    &before.state,
                    before.reason.as_deref(),
                    before.state_changed_at,
                );
            }
            Err(err)
        }
    }
}

/// Shuts a sandbox's VM down and keeps its disk.
pub fn stop(d: &Daemon, id: &SandboxId, request: &StopSandbox) -> Result<Stopped> {
    let grace_ms = request
        .grace_secs
        .unwrap_or(5)
        .min(600)
        .saturating_mul(1000);
    let stopped = if request.if_idle {
        vm::shutdown_if_idle(&d.home, id, grace_ms, Reason::Stop)?
    } else {
        vm::shutdown(&d.home, id, grace_ms, Reason::Stop)?
    };
    let moved = d
        .db()
        .set_state(id.as_str(), &[], "stopped", Some("stop"), now_secs())?;
    if moved && stopped.was_running {
        d.event(
            "sandbox.stopped",
            Some(id.as_str()),
            json!({"clean": stopped.clean, "forced": stopped.forced}),
        );
    }
    Ok(Stopped {
        sandbox: get(d, id)?,
        was_running: stopped.was_running,
        clean: stopped.clean,
        forced: stopped.forced,
        detail: stopped.detail,
    })
}

/// Changes a sandbox's labels, time to live or idle timeout.
pub fn patch(d: &Daemon, id: &SandboxId, request: &PatchSandbox) -> Result<Sandbox> {
    let info = info(d, id)?;
    let row = d
        .db()
        .sandbox(id.as_str())?
        .ok_or_else(|| coded(Code::Unavailable, format!("sandbox {id} has no row yet")))?;
    let mut labels = labels_of(Some(&row), &info.meta);
    let mut ttl_secs = ttl_of(&row);
    let mut expires_at = row.expires_at;
    if let Some(new) = &request.labels {
        if new.get(MADE_BY) != labels.get(MADE_BY) {
            return Err(coded(
                Code::InvalidArgument,
                format!("the label `{MADE_BY}` is fixed when a sandbox is made"),
            ));
        }
        labels = new.clone();
    }
    if let Some(text) = &request.ttl {
        ttl_secs = match duration(text, "ttl")? {
            0 => None,
            secs => Some(secs),
        };
        let created = parse_rfc3339(&info.meta.created).unwrap_or(row.created_at);
        expires_at = ttl_secs.map(|ttl| created + ttl as i64);
        write_deadline(&d.home.sandbox(id), expires_at)?;
        vm::send_deadline(&d.home, id, expires_at.map(|at| at.max(0) as u64))?;
    }
    if let Some(text) = &request.idle_timeout {
        let secs = duration(text, "idle_timeout")?;
        let mut meta = info.meta.clone();
        meta.idle_timeout_secs = Some(secs);
        let path = d.home.sandbox(id).meta();
        let text = serde_json::to_string_pretty(&meta).context("encoding meta.json")?;
        files::write_atomic(&path, text.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
    }
    let image = row
        .spec
        .get("image")
        .and_then(Value::as_str)
        .unwrap_or(images::BUNDLED_NAME)
        .to_owned();
    d.db()
        .set_spec(id.as_str(), &spec(&labels, ttl_secs, &image), expires_at)?;
    d.event(
        "sandbox.updated",
        Some(id.as_str()),
        serde_json::to_value(request).unwrap_or_default(),
    );
    get(d, id)
}

/// Removes stopped sandboxes that tools made for one use and nobody used
/// since.
pub fn prune(d: &Daemon, request: &PruneRequest) -> Result<PruneReport> {
    let keep = request
        .keep
        .iter()
        .filter_map(|id| SandboxId::parse(id).ok())
        .collect();
    let before = store::list(&d.home)?;
    let report = {
        let _changing = d.changing.read().unwrap_or_else(|p| p.into_inner());
        store::prune(
            &d.home,
            &store::PruneOptions {
                older_than_days: request.older_than_days,
                labels: request.made_by.clone(),
                keep,
                dry_run: request.dry_run,
                limit: request.limit,
            },
        )?
    };
    if !request.dry_run {
        for id in &report.removed {
            let _ = d.db().delete_sandbox(id.as_str());
            d.event(
                "sandbox.removed",
                Some(id.as_str()),
                json!({"pruned": true}),
            );
        }
    }
    let info_of = |id: &SandboxId| before.iter().find(|info| info.meta.id == id.as_str());
    Ok(PruneReport {
        removed: report
            .removed
            .iter()
            .map(|id| PrunedSandbox {
                id: id.to_string(),
                made_by: info_of(id).and_then(|info| info.meta.label.clone()),
                last_used_at: info_of(id).and_then(|info| info.last_used.clone()),
            })
            .collect(),
        kept: report
            .kept
            .iter()
            .map(|(id, why)| KeptSandbox {
                id: id.to_string(),
                reason: (*why).to_owned(),
            })
            .collect(),
        failed: report
            .failed
            .iter()
            .map(|(id, why)| KeptSandbox {
                id: id.to_string(),
                reason: why.clone(),
            })
            .collect(),
        dry_run: request.dry_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_creation_time_reads_back_as_the_seconds_it_was_written_from() {
        for secs in [0u64, 86_399, 951_782_400, 1_798_675_200] {
            assert_eq!(
                parse_rfc3339(&crate::clock::rfc3339(secs)),
                Some(secs as i64)
            );
        }
        assert_eq!(parse_rfc3339("yesterday"), None);
    }

    #[test]
    fn what_runs_wins_over_the_row_and_the_row_says_why_a_vm_is_down() {
        assert_eq!(
            state_of(State::Running, Some("failed")),
            SandboxState::Running
        );
        assert_eq!(
            state_of(State::Stopped, Some("failed")),
            SandboxState::Failed
        );
        assert_eq!(
            state_of(State::Stopped, Some("running")),
            SandboxState::Stopped
        );
        assert_eq!(
            state_of(State::Busy, Some("removing")),
            SandboxState::Removing
        );
        assert_eq!(state_of(State::Busy, None), SandboxState::Busy);
    }
}
