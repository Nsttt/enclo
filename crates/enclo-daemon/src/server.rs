//! The HTTP side of the daemon: `/v1` on axum, with JSON bodies.
//!
//! Each route parses its request, runs the matching function of `service`
//! on a blocking thread, and turns the outcome into a response. A failure
//! is an [`ErrorBody`] with the error's code, its message, a request id that
//! the daemon's log names too, and whether the same request may work when
//! sent again.
//!
//! A request field this daemon does not know is refused with
//! `not_supported`, since the request types deny unknown fields: a newer
//! client asked for something this daemon cannot do, and dropping the field
//! would do something else. A malformed request is `invalid_argument`.
//!
//! The routes are the ones `enclo_api::openapi` documents, and a test
//! checks that the two lists match.
//!
//! What this file leaves out: authorization, which is the socket's peer
//! check in `daemon.rs`, and the WebSocket stream of milestone 2.

use std::io::{self, Read};
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use enclo_api::query::*;
use enclo_api::types::*;
use futures_util::StreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{Code, code_of, coded, is_retry};
use crate::home::Dist;
use crate::id::SandboxId;
use crate::service::{self, Daemon, execs, files, sandboxes};
use crate::{images, policy, store, transfer};

type Shared = Arc<Daemon>;

/// The largest JSON body read.
const MAX_JSON: usize = 1024 * 1024;

tokio::task_local! {
    static REQUEST_ID: u64;
}

/// A failure, as a response.
#[derive(Debug)]
pub struct ApiError {
    code: ErrorCode,
    message: String,
    retry: bool,
}

impl ApiError {
    fn new(code: ErrorCode, message: impl Into<String>) -> ApiError {
        ApiError {
            code,
            message: message.into(),
            retry: false,
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> ApiError {
        let code = code_of(&err);
        ApiError {
            code: ErrorCode::parse(code.as_str()).unwrap_or(ErrorCode::Internal),
            message: format!("{err:#}"),
            retry: is_retry(&err),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let id = REQUEST_ID.try_with(|id| *id).unwrap_or(0);
        let request_id = format!("req_{id}");
        eprintln!(
            "enclod: {request_id} failed, {}: {}",
            self.code.as_str(),
            self.message
        );
        let status =
            StatusCode::from_u16(self.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = ErrorBody {
            error: ErrorDetail {
                code: self.code,
                message: self.message,
                request_id,
                retry: self.retry,
            },
        };
        (status, axum::Json(body)).into_response()
    }
}

type Reply<T> = Result<T, ApiError>;

fn json<T: Serialize>(status: StatusCode, value: T) -> Response {
    (status, axum::Json(value)).into_response()
}

/// Runs `work` on a blocking thread.
async fn blocking<T, F>(d: &Shared, work: F) -> Reply<T>
where
    T: Send + 'static,
    F: FnOnce(&Daemon) -> anyhow::Result<T> + Send + 'static,
{
    let d = d.clone();
    tokio::task::spawn_blocking(move || work(&d))
        .await
        .map_err(|e| {
            ApiError::new(
                ErrorCode::Internal,
                format!("the request's work failed: {e}"),
            )
        })?
        .map_err(ApiError::from)
}

/// Reads a JSON body. An empty one is the type's default when `optional`.
async fn body_of<T: DeserializeOwned + Default>(body: Body, optional: bool) -> Reply<T> {
    let bytes = axum::body::to_bytes(body, MAX_JSON)
        .await
        .map_err(|e| ApiError::new(ErrorCode::InvalidArgument, format!("reading the body: {e}")))?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        if optional {
            return Ok(T::default());
        }
        return Err(ApiError::new(
            ErrorCode::InvalidArgument,
            "the request needs a JSON body",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|e| refusal(&e.to_string()))
}

/// A request that did not parse: `not_supported` for a field this daemon
/// does not know, and `invalid_argument` for the rest.
fn refusal(why: &str) -> ApiError {
    if why.contains("unknown field") {
        ApiError::new(
            ErrorCode::NotSupported,
            format!("this daemon does not support a field of the request: {why}"),
        )
    } else {
        ApiError::new(
            ErrorCode::InvalidArgument,
            format!("the request is not valid: {why}"),
        )
    }
}

fn query<T>(query: Result<Query<T>, QueryRejection>) -> Reply<T> {
    query.map(|Query(q)| q).map_err(|e| refusal(&e.body_text()))
}

fn number(text: &str) -> Reply<u64> {
    text.parse().map_err(|_| {
        ApiError::new(
            ErrorCode::InvalidArgument,
            format!("{text:?} is not an exec id, which is a number"),
        )
    })
}

/// Counts the request for the idle exit, and gives it an id for its
/// errors.
async fn track(State(d): State<Shared>, request: Request, next: Next) -> Response {
    let id = d.begin();
    let mut response = REQUEST_ID.scope(id, next.run(request)).await;
    d.end();
    if let Ok(value) = HeaderValue::from_str(&format!("req_{id}")) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

/// The router of `/v1`.
pub fn router(d: Shared) -> Router {
    Router::new()
        .route("/v1/node", get(node))
        .route("/v1/node/exit", post(node_exit))
        .route("/v1/images", get(list_images).post(pull_image))
        .route("/v1/images/{id}", axum::routing::delete(delete_image))
        .route("/v1/sandboxes", post(create).get(list))
        .route("/v1/sandboxes/prune", post(prune))
        .route(
            "/v1/sandboxes/{id}",
            get(get_sandbox).delete(delete_sandbox).patch(patch_sandbox),
        )
        .route("/v1/sandboxes/{id}/stop", post(stop))
        .route("/v1/sandboxes/{id}/start", post(start))
        .route("/v1/sandboxes/{id}/pause", post(pause))
        .route("/v1/sandboxes/{id}/resume", post(pause))
        .route("/v1/sandboxes/{id}/execs", post(start_exec).get(list_execs))
        .route("/v1/sandboxes/{id}/run", post(run))
        .route("/v1/sandboxes/{id}/execs/{eid}", get(get_exec))
        .route("/v1/sandboxes/{id}/execs/{eid}/output", get(output))
        .route("/v1/sandboxes/{id}/execs/{eid}/signal", post(signal))
        .route(
            "/v1/sandboxes/{id}/files",
            get(get_files).put(put_files).delete(delete_files),
        )
        .route("/v1/sandboxes/{id}/logs", get(logs))
        .fallback(no_route)
        .layer(middleware::from_fn_with_state(d.clone(), track))
        .with_state(d)
}

async fn no_route() -> ApiError {
    ApiError::new(
        ErrorCode::NotFound,
        "there is no such route. See GET /v1/node",
    )
}

async fn node(State(d): State<Shared>) -> Reply<Response> {
    let node = blocking(&d, node_report).await?;
    Ok(json(StatusCode::OK, node))
}

/// What `GET /v1/node` says.
pub fn node_report(d: &Daemon) -> anyhow::Result<Node> {
    let infos = store::list(&d.home).unwrap_or_default();
    let up: Vec<_> = infos
        .iter()
        .filter(|info| info.state != store::State::Stopped)
        .collect();
    let reserved = d.admission.reserved();
    let dist = Dist::find(&d.home);
    let mut checks = vec![HealthCheck {
        name: "runtime".to_owned(),
        ok: dist.is_ok(),
        detail: match &dist {
            Ok(dist) => format!("the shim is {}", dist.shim.display()),
            Err(err) => format!("{err:#}"),
        },
    }];
    let db = d.db().version();
    checks.push(HealthCheck {
        name: "state".to_owned(),
        ok: db.is_ok(),
        detail: match db {
            Ok(version) => format!("state.db at schema version {version}"),
            Err(err) => format!("{err:#}"),
        },
    });
    let free = crate::files::free_bytes(d.home.root()).unwrap_or(0);
    Ok(Node {
        version: service::reported_version(),
        api: enclo_api::API.to_owned(),
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        pid: std::process::id(),
        started_at: service::rfc3339(d.started_unix as i64),
        capacity: Capacity {
            host_cpus: d.budget.host_cpus,
            host_memory_mib: d.budget.host_memory_mib,
            cpus: d.budget.cpus,
            memory_mib: d.budget.memory_mib,
            committed_cpus: up.iter().map(|i| u32::from(i.meta.cpus)).sum::<u32>() + reserved.cpus,
            committed_memory_mib: up.iter().map(|i| u64::from(i.meta.memory_mib)).sum::<u64>()
                + reserved.memory_mib,
            running_sandboxes: up.len() as u64,
            max_sandbox_cpus: store::max_cpus(),
            max_sandbox_memory_mib: store::max_memory_mib(),
            default_cpus: store::default_cpus(&d.home).unwrap_or(store::DEFAULT_CPUS),
            default_memory_mib: store::default_memory_mib(&d.home)
                .unwrap_or(store::DEFAULT_MEMORY_MIB),
        },
        disk: DiskInfo {
            sandbox_disk_mib: dist.as_ref().map_or(0, sandboxes::disk_mib_of),
            free_bytes: free,
        },
        health: Health {
            ok: checks.iter().all(|c| c.ok),
            checks,
        },
        images: images::names(d),
        policies: policy::available(
            crate::config::load(&d.home).is_ok_and(|config| config.open_enabled()),
        )
        .iter()
        .map(|p| p.as_str().to_owned())
        .collect(),
    })
}

async fn node_exit(State(d): State<Shared>) -> StatusCode {
    if d.system {
        // systemd runs it, and only systemd stops it: `enclo deploy`
        // restarts it on an upgrade.
        eprintln!("enclod: refused a request to exit, since systemd runs this daemon");
        return StatusCode::CONFLICT;
    }
    eprintln!("enclod: asked to exit");
    d.exit();
    StatusCode::ACCEPTED
}

async fn list_images(State(d): State<Shared>) -> Reply<Response> {
    let images = blocking(&d, images::list).await?;
    Ok(json(StatusCode::OK, ImageList { images }))
}

async fn pull_image(State(d): State<Shared>, body: Body) -> Reply<Response> {
    let request: PullImage = body_of(body, true).await?;
    let info = blocking(&d, move |d| {
        if images::is_bundled(&request.image) {
            return images::pull_bundled(d);
        }
        let image = images::pull(d, &request.image)?;
        images::list(d)?
            .into_iter()
            .find(|i| i.digest.as_deref() == Some(image.digest.as_str()))
            .ok_or_else(|| anyhow::anyhow!("the image was built and is not in the list"))
    })
    .await?;
    Ok(json(StatusCode::OK, info))
}

async fn delete_image(State(d): State<Shared>, Path(id): Path<String>) -> Reply<Response> {
    let info = blocking(&d, move |d| images::remove(d, &id)).await?;
    Ok(json(StatusCode::OK, info))
}

async fn create(
    State(d): State<Shared>,
    q: Result<Query<CreateQuery>, QueryRejection>,
    body: Body,
) -> Reply<Response> {
    let q = query(q)?;
    let request: CreateSandbox = body_of(body, true).await?;
    let wait = q.wait.unwrap_or(true);
    let start = q.start.unwrap_or(true);
    let mut sandbox = blocking(&d, move |d| sandboxes::create(d, &request, start && wait)).await?;
    if start && !wait {
        // The boot goes on after the reply, and the row says `creating`
        // until it ends.
        let id = SandboxId::parse(&sandbox.id).map_err(ApiError::from)?;
        let _ = d.db().set_state(
            id.as_str(),
            &["stopped"],
            "creating",
            None,
            service::now_secs(),
        );
        sandbox.state = SandboxState::Creating;
        let worker = d.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(err) = sandboxes::boot(&worker, &id) {
                eprintln!("enclod: booting {id}: {err:#}");
            }
        });
    }
    Ok(json(StatusCode::CREATED, sandbox))
}

async fn list(
    State(d): State<Shared>,
    q: Result<Query<ListQuery>, QueryRejection>,
) -> Reply<Response> {
    let q = query(q)?;
    let label = match &q.label {
        None => None,
        Some(text) => Some(
            text.split_once('=')
                .ok_or_else(|| ApiError::new(ErrorCode::InvalidArgument, "`label` is key=value"))?,
        ),
    }
    .map(|(k, v)| (k.to_owned(), v.to_owned()));
    let all = blocking(&d, sandboxes::list).await?;
    let sandboxes = all
        .into_iter()
        .filter(|s| {
            q.state
                .as_deref()
                .is_none_or(|state| s.state.as_str() == state)
        })
        .filter(|s| {
            label
                .as_ref()
                .is_none_or(|(k, v)| s.labels.get(k) == Some(v))
        })
        .collect();
    Ok(json(StatusCode::OK, SandboxList { sandboxes }))
}

async fn get_sandbox(State(d): State<Shared>, Path(id): Path<String>) -> Reply<Response> {
    let sandbox = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        sandboxes::get(d, &id)
    })
    .await?;
    Ok(json(StatusCode::OK, sandbox))
}

async fn delete_sandbox(
    State(d): State<Shared>,
    Path(id): Path<String>,
    q: Result<Query<DeleteQuery>, QueryRejection>,
) -> Reply<StatusCode> {
    let force = query(q)?.force.unwrap_or(false);
    blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        sandboxes::remove(d, &id, force)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn patch_sandbox(
    State(d): State<Shared>,
    Path(id): Path<String>,
    body: Body,
) -> Reply<Response> {
    let request: PatchSandbox = body_of(body, false).await?;
    let sandbox = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        sandboxes::patch(d, &id, &request)
    })
    .await?;
    Ok(json(StatusCode::OK, sandbox))
}

async fn stop(State(d): State<Shared>, Path(id): Path<String>, body: Body) -> Reply<Response> {
    let request: StopSandbox = body_of(body, true).await?;
    let stopped = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        sandboxes::stop(d, &id, &request)
    })
    .await?;
    Ok(json(StatusCode::OK, stopped))
}

async fn start(State(d): State<Shared>, Path(id): Path<String>) -> Reply<Response> {
    let sandbox = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        sandboxes::boot(d, &id)?;
        sandboxes::get(d, &id)
    })
    .await?;
    Ok(json(StatusCode::OK, sandbox))
}

async fn pause() -> ApiError {
    ApiError::new(
        ErrorCode::NotSupported,
        "pause and resume are not supported: the VMM this release pins cannot pause a VM",
    )
}

async fn prune(State(d): State<Shared>, body: Body) -> Reply<Response> {
    let request: PruneRequest = body_of_required(body).await?;
    let report = blocking(&d, move |d| {
        let report = sandboxes::prune(d, &request)?;
        Ok(report)
    })
    .await?;
    Ok(json(StatusCode::OK, report))
}

/// A JSON body for a type with no default.
async fn body_of_required<T: DeserializeOwned>(body: Body) -> Reply<T> {
    let bytes = axum::body::to_bytes(body, MAX_JSON)
        .await
        .map_err(|e| ApiError::new(ErrorCode::InvalidArgument, format!("reading the body: {e}")))?;
    serde_json::from_slice(&bytes).map_err(|e| refusal(&e.to_string()))
}

async fn start_exec(
    State(d): State<Shared>,
    Path(id): Path<String>,
    body: Body,
) -> Reply<Response> {
    let request: StartExec = body_of(body, false).await?;
    let exec = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        execs::start(d, &id, &request)
    })
    .await?;
    Ok(json(StatusCode::CREATED, exec))
}

async fn list_execs(
    State(d): State<Shared>,
    Path(id): Path<String>,
    q: Result<Query<ExecsQuery>, QueryRejection>,
) -> Reply<Response> {
    let running = query(q)?.running.unwrap_or(false);
    let execs = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        execs::list(d, &id, running)
    })
    .await?;
    Ok(json(StatusCode::OK, ExecList { execs }))
}

async fn run(State(d): State<Shared>, Path(id): Path<String>, body: Body) -> Reply<Response> {
    let request: RunExec = body_of(body, false).await?;
    let output = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        execs::run(d, &id, &request)
    })
    .await?;
    Ok(json(StatusCode::OK, output))
}

async fn get_exec(
    State(d): State<Shared>,
    Path((id, eid)): Path<(String, String)>,
) -> Reply<Response> {
    let number = number(&eid)?;
    let exec = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        execs::get(d, &id, number)
    })
    .await?;
    Ok(json(StatusCode::OK, exec))
}

async fn output(
    State(d): State<Shared>,
    Path((id, eid)): Path<(String, String)>,
    q: Result<Query<OutputQuery>, QueryRejection>,
) -> Reply<Response> {
    let number = number(&eid)?;
    let q = query(q)?;
    let output = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        let until_exit = q.until_exit.unwrap_or(false);
        execs::output(d, &id, number, &q, until_exit)
    })
    .await?;
    Ok(json(StatusCode::OK, output))
}

async fn signal(
    State(d): State<Shared>,
    Path((id, eid)): Path<(String, String)>,
    body: Body,
) -> Reply<Response> {
    let number = number(&eid)?;
    let request: SignalExec = body_of(body, true).await?;
    let signalled = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        execs::signal(d, &id, number, request.signal.as_deref())
    })
    .await?;
    Ok(json(StatusCode::OK, signalled))
}

/// The format of a files request.
fn format_of(q: &FilesQuery) -> Reply<&str> {
    match q.format.as_deref().unwrap_or("content") {
        format @ ("content" | "list" | "tar") => Ok(format),
        other => Err(ApiError::new(
            ErrorCode::InvalidArgument,
            format!("`format` is content, list or tar, got {other:?}"),
        )),
    }
}

async fn get_files(
    State(d): State<Shared>,
    Path(id): Path<String>,
    q: Result<Query<FilesQuery>, QueryRejection>,
) -> Reply<Response> {
    let q = query(q)?;
    match format_of(&q)? {
        "list" => {
            let list = blocking(&d, move |d| {
                let id = sandboxes::resolve(d, &id)?;
                files::list(d, &id, &q.path)
            })
            .await?;
            Ok(json(StatusCode::OK, list))
        }
        "tar" => tar_out(d, id, q.path).await,
        _ => {
            let max = q.max_bytes.unwrap_or(transfer::DEFAULT_READ_BYTES);
            let content = blocking(&d, move |d| {
                let id = sandboxes::resolve(d, &id)?;
                files::read(d, &id, &q.path, max)
            })
            .await?;
            Ok(json(StatusCode::OK, content))
        }
    }
}

/// Sends a path as a tar stream. The status is sent once the first bytes
/// are in, so a path that does not exist is an error and not an empty
/// stream. A failure after that cuts the stream short, which the client
/// sees as an incomplete archive.
async fn tar_out(d: Shared, id: String, path: String) -> Reply<Response> {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(4);
    let (first_tx, first_rx) = tokio::sync::oneshot::channel::<anyhow::Result<()>>();
    let worker = d.clone();
    tokio::task::spawn_blocking(move || {
        let opened =
            sandboxes::resolve(&worker, &id).and_then(|id| files::tar_out(&worker, &id, &path));
        let mut out = match opened {
            Ok(out) => out,
            Err(err) => {
                let _ = first_tx.send(Err(err));
                return;
            }
        };
        let mut buffer = vec![0u8; 64 * 1024];
        let first = match out.read(&mut buffer) {
            Ok(0) => {
                let _ = first_tx.send(out.finish().and_then(|_| {
                    Err(coded(
                        Code::Internal,
                        format!("the sandbox sent nothing for {path}"),
                    ))
                }));
                return;
            }
            Ok(n) => n,
            Err(e) => {
                let _ = first_tx.send(Err(e.into()));
                return;
            }
        };
        let _ = first_tx.send(Ok(()));
        if tx
            .blocking_send(Ok(Bytes::copy_from_slice(&buffer[..first])))
            .is_err()
        {
            return;
        }
        loop {
            match out.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if tx
                        .blocking_send(Ok(Bytes::copy_from_slice(&buffer[..n])))
                        .is_err()
                    {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    return;
                }
            }
        }
        if let Err(err) = out.finish() {
            eprintln!("enclod: a tar stream ended badly: {err:#}");
            let _ = tx.blocking_send(Err(io::Error::other(format!("{err:#}"))));
        }
    });
    first_rx
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal, "the stream's work ended early"))?
        .map_err(ApiError::from)?;
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-tar")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

/// A request body as a blocking reader, for a tar stream into a sandbox.
struct BodyReader {
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, io::Error>>,
    pending: Bytes,
}

impl Read for BodyReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.pending.is_empty() {
            match self.rx.blocking_recv() {
                None => return Ok(0),
                Some(Ok(bytes)) => self.pending = bytes,
                Some(Err(e)) => return Err(e),
            }
        }
        let n = buffer.len().min(self.pending.len());
        buffer[..n].copy_from_slice(&self.pending[..n]);
        self.pending = self.pending.slice(n..);
        Ok(n)
    }
}

async fn put_files(
    State(d): State<Shared>,
    Path(id): Path<String>,
    q: Result<Query<FilesQuery>, QueryRejection>,
    body: Body,
) -> Reply<Response> {
    let q = query(q)?;
    match format_of(&q)? {
        "tar" => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(8);
            tokio::spawn(async move {
                let mut stream = body.into_data_stream();
                while let Some(item) = stream.next().await {
                    let item = item.map_err(io::Error::other);
                    let failed = item.is_err();
                    if tx.send(item).await.is_err() || failed {
                        break;
                    }
                }
            });
            let summary = blocking(&d, move |d| {
                let id = sandboxes::resolve(d, &id)?;
                let mut reader = BodyReader {
                    rx,
                    pending: Bytes::new(),
                };
                files::tar_in(d, &id, &q.path, &mut reader)
            })
            .await?;
            Ok(json(StatusCode::OK, summary))
        }
        "list" => Err(ApiError::new(
            ErrorCode::InvalidArgument,
            "`format=list` is for GET. PUT takes content or tar",
        )),
        _ => {
            let content = axum::body::to_bytes(body, transfer::MAX_WRITE_BYTES)
                .await
                .map_err(|_| {
                    ApiError::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "one file is at most {} bytes. Send a larger one as tar",
                            transfer::MAX_WRITE_BYTES
                        ),
                    )
                })?;
            let written = blocking(&d, move |d| {
                let id = sandboxes::resolve(d, &id)?;
                files::write(d, &id, &q.path, &content)
            })
            .await?;
            Ok(json(StatusCode::OK, written))
        }
    }
}

async fn delete_files(
    State(d): State<Shared>,
    Path(id): Path<String>,
    q: Result<Query<FilesQuery>, QueryRejection>,
) -> Reply<Response> {
    let q = query(q)?;
    let removed = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        files::remove(d, &id, &q.path)
    })
    .await?;
    Ok(json(StatusCode::OK, removed))
}

async fn logs(
    State(d): State<Shared>,
    Path(id): Path<String>,
    q: Result<Query<LogsQuery>, QueryRejection>,
) -> Reply<Response> {
    let q = query(q)?;
    let text = blocking(&d, move |d| {
        let id = sandboxes::resolve(d, &id)?;
        let paths = d.home.sandbox(&id);
        let path = match q.source.as_deref().unwrap_or("console") {
            "console" => paths.run_dir().join("console.log"),
            "shim" => paths.shim_log(),
            "decisions" => {
                return Err(coded(
                    Code::NotSupported,
                    "the network decision log arrives with network policies",
                ));
            }
            other => {
                return Err(coded(
                    Code::InvalidArgument,
                    format!("`source` is console or shim, got {other:?}"),
                ));
            }
        };
        let tail = q.tail_bytes.unwrap_or(64 * 1024).min(16 * 1024 * 1024);
        Ok(String::from_utf8_lossy(&last_bytes(&path, tail)?).into_owned())
    })
    .await?;
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text,
    )
        .into_response())
}

/// The last `max` bytes of a file, or nothing for one that does not exist.
fn last_bytes(path: &std::path::Path, max: u64) -> io::Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(max)))?;
    let mut bytes = Vec::new();
    file.take(max).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests;
