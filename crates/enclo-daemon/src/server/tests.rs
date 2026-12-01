//! The routes, served on a real socket by a daemon of a temporary home and
//! driven by the real client. The dist is four stand-in files, so a
//! sandbox can be made, changed and removed, and nothing boots.

use std::collections::BTreeMap;
use std::fs;

use enclo_api::client::{Body as ClientBody, Client};
use serde_json::{Value, json};

use super::*;
use crate::error::{Code, code_of};
use crate::home::{Home, ROOT_IMAGE, SHIM, SYSTEM_IMAGE, TEMPLATE};
use crate::id::SandboxId;
use crate::policy::Policy;
use crate::testing::TempDir;

/// A daemon serving a temporary home.
struct Served {
    _tmp: TempDir,
    client: Client,
    daemon: Shared,
    _runtime: tokio::runtime::Runtime,
}

fn served(name: &str) -> Served {
    let tmp = TempDir::short(name);
    let home = Home::at(tmp.path().join("h"));
    home.ensure().unwrap();
    let dist = home.root().join("dist").join("current");
    fs::create_dir_all(&dist).unwrap();
    for file in [SHIM, SYSTEM_IMAGE, ROOT_IMAGE] {
        fs::write(dist.join(file), b"stand-in").unwrap();
    }
    // A template of 64 MiB, all holes.
    let template = fs::File::create(dist.join(TEMPLATE)).unwrap();
    template.set_len(64 * 1024 * 1024).unwrap();
    let daemon = Arc::new(Daemon::open(home).unwrap());
    let run = tmp.path().join("r");
    fs::create_dir(&run).unwrap();
    let listener = enclo_api::unix::bind(&run, "s").unwrap();
    listener.set_nonblocking(true).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let router = router(daemon.clone());
    runtime.spawn(async move {
        let listener = tokio::net::UnixListener::from_std(listener).unwrap();
        axum::serve(listener, router).await.unwrap();
    });
    Served {
        client: Client::at(&run, "s"),
        _tmp: tmp,
        daemon,
        _runtime: runtime,
    }
}

fn stopped(name: Option<&str>) -> CreateSandbox {
    CreateSandbox {
        name: name.map(str::to_owned),
        ..CreateSandbox::default()
    }
}

fn create(s: &Served, request: &CreateSandbox) -> anyhow::Result<Sandbox> {
    s.client.create(request, true, false)
}

/// Sends raw JSON, for requests the typed client cannot make.
fn raw(s: &Served, method: &str, target: &str, body: Value) -> anyhow::Result<Value> {
    s.client.call(
        method,
        target,
        ClientBody::Json(serde_json::to_vec(&body).unwrap()),
    )
}

#[test]
fn every_documented_route_is_served() {
    let s = served("routes");
    for route in enclo_api::openapi::routes() {
        let (method, path) = route.split_once(' ').unwrap();
        let target = path.replace("{id}", "sb_aaaaaaaa").replace("{eid}", "1");
        let target = if target.ends_with("/files") {
            format!("{target}?path=/x")
        } else {
            target
        };
        if target == "/v1/node/exit" {
            continue;
        }
        let response = s
            .client
            .send(method, &target, ClientBody::Json(b"{}".to_vec()))
            .unwrap();
        assert_ne!(response.status, 405, "{route}");
        if response.status / 100 != 2 {
            let err = enclo_api::client::error_of(response);
            assert!(
                !format!("{err}").contains("no such route"),
                "{route}: {err}"
            );
        }
    }
}

#[test]
fn a_route_that_does_not_exist_is_not_found_with_a_request_id() {
    let s = served("noroute");
    let response = s
        .client
        .send("GET", "/v1/nothing", ClientBody::None)
        .unwrap();
    assert_eq!(response.status, 404);
    assert!(response.header("x-request-id").unwrap().starts_with("req_"));
}

#[test]
fn the_node_says_its_version_and_what_it_has() {
    let s = served("node");
    let node = s.client.node().unwrap();
    assert_eq!(node.version, service::VERSION);
    assert_eq!(node.api, "v1");
    assert_eq!(node.disk.sandbox_disk_mib, 64);
    assert_eq!(node.images, ["alpine"]);
    assert_eq!(node.policies, ["public", "none"]);
    assert!(node.health.ok, "{:?}", node.health);
    assert_eq!(node.capacity.running_sandboxes, 0);
}

#[test]
fn a_field_this_daemon_does_not_know_is_not_supported_and_never_dropped() {
    let s = served("unknown");
    let err = raw(&s, "POST", "/v1/sandboxes?start=false", json!({"gpus": 1})).unwrap_err();
    assert_eq!(code_of(&err), Code::NotSupported);
    assert!(format!("{err}").contains("gpus"), "{err}");
    let err = raw(
        &s,
        "POST",
        "/v1/sandboxes?start=false",
        json!({"resources": {"cpus": "two"}}),
    )
    .unwrap_err();
    assert_eq!(code_of(&err), Code::InvalidArgument);
    // Nothing was made by either.
    assert!(s.client.list().unwrap().is_empty());
}

#[test]
fn what_this_daemon_cannot_honour_is_refused_with_not_supported() {
    let s = served("unsupported");
    let refused = [
        CreateSandbox {
            network: Some(NetworkRequest {
                policy: Some("agent-default".into()),
            }),
            ..CreateSandbox::default()
        },
        CreateSandbox {
            secrets: vec![json!({"name": "key"})],
            ..CreateSandbox::default()
        },
        CreateSandbox {
            volumes: vec![json!({"name": "v"})],
            ..CreateSandbox::default()
        },
        CreateSandbox {
            resources: Some(Resources {
                disk_mib: Some(8192),
                ..Resources::default()
            }),
            ..CreateSandbox::default()
        },
    ];
    for request in refused {
        let err = create(&s, &request).unwrap_err();
        assert_eq!(code_of(&err), Code::NotSupported, "{request:?}: {err}");
    }
    // An image is pulled, but what is not a reference never reaches a
    // registry.
    let err = create(
        &s,
        &CreateSandbox {
            image: Some("Not An Image".into()),
            ..CreateSandbox::default()
        },
    )
    .unwrap_err();
    assert_eq!(code_of(&err), Code::InvalidArgument, "{err}");
    let err = s
        .client
        .send("POST", "/v1/sandboxes/sb_aaaaaaaa/pause", ClientBody::None)
        .map(enclo_api::client::error_of)
        .unwrap();
    assert_eq!(code_of(&err), Code::NotSupported);
    assert!(s.client.list().unwrap().is_empty());
}

#[test]
fn a_sandbox_is_made_found_by_name_changed_and_removed() {
    let s = served("lifecycle");
    let made = create(
        &s,
        &CreateSandbox {
            name: Some("dev".into()),
            network: Some(NetworkRequest {
                policy: Some("none".into()),
            }),
            labels: BTreeMap::from([("task".into(), "4812".into())]),
            resources: Some(Resources {
                cpus: Some(1),
                memory_mib: Some(512),
                disk_mib: Some(64),
            }),
            ..CreateSandbox::default()
        },
    )
    .unwrap();
    assert_eq!(made.state, SandboxState::Stopped);
    assert_eq!(made.network.policy, "none");
    assert_eq!((made.resources.cpus, made.resources.memory_mib), (1, 512));
    // A sandbox with a name has no time to live unless it asks for one.
    assert_eq!((made.ttl_secs, made.expires_at.as_deref()), (None, None));
    let found = s.client.get("dev").unwrap();
    assert_eq!(found.id, made.id);
    assert_eq!(found.labels["task"], "4812");

    let changed = s
        .client
        .patch(
            "dev",
            &PatchSandbox {
                ttl: Some("2h".into()),
                idle_timeout: Some("30m".into()),
                labels: Some(BTreeMap::from([("task".into(), "4813".into())])),
            },
        )
        .unwrap();
    assert_eq!(changed.ttl_secs, Some(7200));
    assert!(changed.expires_at.is_some());
    assert_eq!(changed.idle_timeout_secs, 1800);
    assert_eq!(changed.labels["task"], "4813");
    let deadline = fs::read_to_string(
        s.daemon
            .home
            .sandbox(&SandboxId::parse(&made.id).unwrap())
            .expires(),
    )
    .unwrap();
    assert!(deadline.trim().parse::<i64>().unwrap() > service::now_secs());

    s.client.delete("dev", false).unwrap();
    let err = s.client.get(&made.id).unwrap_err();
    assert_eq!(code_of(&err), Code::NotFound);
    assert!(s.daemon.db().sandbox(&made.id).unwrap().is_none());
}

#[test]
fn a_sandbox_without_a_name_gets_the_default_time_to_live() {
    let s = served("ttl");
    let made = create(&s, &stopped(None)).unwrap();
    assert_eq!(made.ttl_secs, Some(sandboxes::DEFAULT_TTL_SECS));
    let never = create(
        &s,
        &CreateSandbox {
            ttl: Some("0".into()),
            ..CreateSandbox::default()
        },
    )
    .unwrap();
    assert_eq!(never.ttl_secs, None);
}

#[test]
fn a_sandbox_past_its_deadline_is_removed_by_the_reconciler() {
    let s = served("expire");
    let made = create(&s, &stopped(None)).unwrap();
    {
        let db = s.daemon.db();
        let row = db.sandbox(&made.id).unwrap().unwrap();
        db.set_spec(&made.id, &row.spec, Some(service::now_secs() - 1))
            .unwrap();
    }
    service::reconcile::pass(&s.daemon).unwrap();
    assert!(s.client.find(&made.id).unwrap().is_none());
    let events = s.daemon.db().events(Some(&made.id), 10).unwrap();
    assert_eq!(events.last().unwrap().kind, "sandbox.expired");
}

#[test]
fn a_sandbox_made_without_the_daemon_is_adopted_and_one_removed_by_hand_is_forgotten() {
    let s = served("adopt");
    let dist = crate::home::Dist::find(&s.daemon.home).unwrap();
    let meta = crate::store::create(
        &s.daemon.home,
        &dist,
        &crate::store::CreateOptions::default(),
    )
    .unwrap();
    service::reconcile::pass(&s.daemon).unwrap();
    let row = s.daemon.db().sandbox(&meta.id).unwrap().unwrap();
    assert_eq!(row.state, "stopped");
    assert_eq!(
        row.expires_at.map(|at| at - row.state_changed_at),
        Some(sandboxes::DEFAULT_TTL_SECS as i64)
    );
    fs::remove_dir_all(
        s.daemon
            .home
            .sandbox(&SandboxId::parse(&meta.id).unwrap())
            .dir(),
    )
    .unwrap();
    service::reconcile::pass(&s.daemon).unwrap();
    assert!(s.daemon.db().sandbox(&meta.id).unwrap().is_none());
}

#[test]
fn a_row_that_should_have_a_vm_and_has_none_is_failed_by_the_reconciler() {
    let s = served("failed");
    let made = create(&s, &stopped(Some("box"))).unwrap();
    s.daemon
        .db()
        .set_state(&made.id, &[], "running", None, service::now_secs())
        .unwrap();
    service::reconcile::pass(&s.daemon).unwrap();
    let found = s.client.get(&made.id).unwrap();
    assert_eq!(found.state, SandboxState::Failed);
    assert_eq!(found.reason.as_deref(), Some("shim_exited"));
}

#[test]
fn prune_removes_only_what_a_tool_made_and_keeps_what_it_is_told_to() {
    let s = served("prune");
    let tool = |s: &Served| {
        create(
            s,
            &CreateSandbox {
                labels: BTreeMap::from([(sandboxes::MADE_BY.into(), "mcp".into())]),
                ..CreateSandbox::default()
            },
        )
        .unwrap()
    };
    let (gone, kept) = (tool(&s), tool(&s));
    let mine = create(&s, &stopped(None)).unwrap();
    let report = s
        .client
        .prune(&PruneRequest {
            older_than_days: 0,
            made_by: vec!["mcp".into()],
            dry_run: false,
            limit: None,
            keep: vec![kept.id.clone()],
        })
        .unwrap();
    let removed: Vec<&str> = report.removed.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(removed, [gone.id.as_str()]);
    assert_eq!(report.removed[0].made_by.as_deref(), Some("mcp"));
    assert!(s.client.find(&kept.id).unwrap().is_some());
    assert!(s.client.find(&mine.id).unwrap().is_some());
    assert!(s.daemon.db().sandbox(&gone.id).unwrap().is_none());
}

#[test]
fn the_made_by_label_cannot_be_changed() {
    let s = served("madeby");
    let made = create(
        &s,
        &CreateSandbox {
            labels: BTreeMap::from([(sandboxes::MADE_BY.into(), "mcp".into())]),
            ..CreateSandbox::default()
        },
    )
    .unwrap();
    let err = s
        .client
        .patch(
            &made.id,
            &PatchSandbox {
                labels: Some(BTreeMap::new()),
                ..PatchSandbox::default()
            },
        )
        .unwrap_err();
    assert_eq!(code_of(&err), Code::InvalidArgument);
}

#[test]
fn a_list_can_be_narrowed_by_state_and_label() {
    let s = served("filters");
    create(
        &s,
        &CreateSandbox {
            labels: BTreeMap::from([("team".into(), "a".into())]),
            ..CreateSandbox::default()
        },
    )
    .unwrap();
    create(&s, &stopped(None)).unwrap();
    let list: SandboxList = s
        .client
        .call("GET", "/v1/sandboxes?label=team%3Da", ClientBody::None)
        .unwrap();
    assert_eq!(list.sandboxes.len(), 1);
    let list: SandboxList = s
        .client
        .call("GET", "/v1/sandboxes?state=running", ClientBody::None)
        .unwrap();
    assert!(list.sandboxes.is_empty());
    let err = s
        .client
        .call::<SandboxList>("GET", "/v1/sandboxes?colour=red", ClientBody::None)
        .unwrap_err();
    assert_eq!(code_of(&err), Code::NotSupported);
}

#[test]
fn open_is_refused_until_the_config_enables_it_and_always_for_the_mcp_server() {
    let s = served("policy-open");
    let open = |labels: &[(&str, &str)]| CreateSandbox {
        network: Some(NetworkRequest {
            policy: Some("open".into()),
        }),
        labels: labels
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        ..CreateSandbox::default()
    };
    let err = create(&s, &open(&[])).unwrap_err();
    assert_eq!(code_of(&err), Code::PolicyDenied, "{err:#}");
    assert!(format!("{err:#}").contains("not enabled"), "{err:#}");
    let err = create(
        &s,
        &CreateSandbox {
            network: Some(NetworkRequest {
                policy: Some("lan".into()),
            }),
            ..CreateSandbox::default()
        },
    )
    .unwrap_err();
    assert_eq!(code_of(&err), Code::NotSupported, "{err:#}");

    crate::config::set(&s.daemon.home, crate::config::OPEN, json!(true)).unwrap();
    assert_eq!(
        s.client.node().unwrap().policies,
        ["public", "none", "open"]
    );
    let made = create(&s, &open(&[])).unwrap();
    assert_eq!(made.network.policy, "open");
    let meta = crate::store::load(&s.daemon.home, &SandboxId::parse(&made.id).unwrap()).unwrap();
    assert_eq!((meta.network, meta.policy()), (true, Policy::Open));

    // The MCP server cannot ask for it, nor get it by copying a sandbox
    // that has it.
    let err = create(&s, &open(&[("made-by", "mcp")])).unwrap_err();
    assert_eq!(code_of(&err), Code::PolicyDenied, "{err:#}");
    let copy = CreateSandbox {
        from: Some(made.id.clone()),
        labels: BTreeMap::from([("made-by".into(), "mcp".into())]),
        ..CreateSandbox::default()
    };
    assert_eq!(code_of(&create(&s, &copy).unwrap_err()), Code::PolicyDenied);
    // A person's copy keeps it.
    let kept = create(
        &s,
        &CreateSandbox {
            from: Some(made.id),
            ..CreateSandbox::default()
        },
    )
    .unwrap();
    assert_eq!(kept.network.policy, "open");
}
