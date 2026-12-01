//! The OpenAPI 3.1 document of `/v1`, generated from the types in this
//! crate.
//!
//! Each route is a function here that does nothing: its attribute is the
//! route's description. The daemon's router in `enclo_daemon::server` is
//! the implementation, and a test there checks that the two list the same
//! routes. [`document`] is what `openapi.json` at the root of this crate
//! holds, and a test fails when that file is stale. Write it again with
//! `ENCLO_WRITE_OPENAPI=1 cargo test -p enclo-api`.

#![allow(dead_code)]

use utoipa::OpenApi;

use crate::query::*;
use crate::types::*;

/// The document, as pretty JSON with a final newline.
pub fn document() -> String {
    let mut text = ApiDoc::openapi()
        .to_pretty_json()
        .expect("the document serializes");
    text.push('\n');
    text
}

/// Every route as `METHOD /path`, for the daemon's test.
pub fn routes() -> Vec<String> {
    let doc = ApiDoc::openapi();
    let mut routes = Vec::new();
    for (path, item) in &doc.paths.paths {
        for (method, op) in [
            ("GET", &item.get),
            ("POST", &item.post),
            ("PUT", &item.put),
            ("PATCH", &item.patch),
            ("DELETE", &item.delete),
        ] {
            if op.is_some() {
                routes.push(format!("{method} {path}"));
            }
        }
    }
    routes.sort();
    routes
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "enclo",
        description = "The API of the enclo daemon. It is served on a Unix socket, \
                       `~/.enclo/run/enclod.sock` for a per-user daemon, and lets in only \
                       the user the daemon runs as.",
        license(name = "MIT"),
        version = "1",
    ),
    paths(
        create_sandbox,
        list_sandboxes,
        get_sandbox,
        delete_sandbox,
        patch_sandbox,
        stop_sandbox,
        start_sandbox,
        pause_sandbox,
        resume_sandbox,
        prune_sandboxes,
        start_exec,
        list_execs,
        run_exec,
        get_exec,
        exec_output,
        signal_exec,
        get_files,
        put_files,
        delete_files,
        get_logs,
        get_node,
        node_exit,
        list_images,
        pull_image,
        delete_image,
    ),
    components(schemas(ErrorBody, ErrorDetail, ErrorCode, Data))
)]
struct ApiDoc;

/// Creates a sandbox and boots it. Returns when it is `running` or has
/// failed, or at once with `?wait=false`.
#[utoipa::path(post, path = "/v1/sandboxes", params(CreateQuery), request_body = CreateSandbox,
    responses((status = 201, body = Sandbox), (status = "4XX", body = ErrorBody),
        (status = "5XX", body = ErrorBody)))]
fn create_sandbox() {}

#[utoipa::path(get, path = "/v1/sandboxes", params(ListQuery),
    responses((status = 200, body = SandboxList)))]
fn list_sandboxes() {}

/// `{id}` is an id or a name.
#[utoipa::path(get, path = "/v1/sandboxes/{id}", params(("id" = String, Path)),
    responses((status = 200, body = Sandbox), (status = 404, body = ErrorBody)))]
fn get_sandbox() {}

/// Stops the sandbox at once and removes it with its disk.
#[utoipa::path(delete, path = "/v1/sandboxes/{id}", params(("id" = String, Path), DeleteQuery),
    responses((status = 204), (status = 409, body = ErrorBody), (status = 404, body = ErrorBody)))]
fn delete_sandbox() {}

#[utoipa::path(patch, path = "/v1/sandboxes/{id}", params(("id" = String, Path)),
    request_body = PatchSandbox, responses((status = 200, body = Sandbox)))]
fn patch_sandbox() {}

/// Shuts the VM down cleanly and keeps the disk.
#[utoipa::path(post, path = "/v1/sandboxes/{id}/stop", params(("id" = String, Path)),
    request_body = StopSandbox, responses((status = 200, body = Stopped)))]
fn stop_sandbox() {}

/// Boots a sandbox that is `stopped` or `failed`. A command started in a
/// stopped sandbox boots it too.
#[utoipa::path(post, path = "/v1/sandboxes/{id}/start", params(("id" = String, Path)),
    responses((status = 200, body = Sandbox), (status = 503, body = ErrorBody)))]
fn start_sandbox() {}

/// Not supported until the VMM can pause a VM.
#[utoipa::path(post, path = "/v1/sandboxes/{id}/pause", params(("id" = String, Path)),
    responses((status = 501, body = ErrorBody)))]
fn pause_sandbox() {}

/// Not supported until the VMM can pause a VM.
#[utoipa::path(post, path = "/v1/sandboxes/{id}/resume", params(("id" = String, Path)),
    responses((status = 501, body = ErrorBody)))]
fn resume_sandbox() {}

/// Removes stopped sandboxes that tools made for one use, have no name,
/// and were not used for the given number of days.
#[utoipa::path(post, path = "/v1/sandboxes/prune", request_body = PruneRequest,
    responses((status = 200, body = PruneReport)))]
fn prune_sandboxes() {}

/// Starts a process and returns its id at once. A stopped sandbox is
/// booted first.
#[utoipa::path(post, path = "/v1/sandboxes/{id}/execs", params(("id" = String, Path)),
    request_body = StartExec, responses((status = 201, body = Exec),
        (status = 429, body = ErrorBody)))]
fn start_exec() {}

#[utoipa::path(get, path = "/v1/sandboxes/{id}/execs", params(("id" = String, Path), ExecsQuery),
    responses((status = 200, body = ExecList)))]
fn list_execs() {}

/// Starts a process, waits a bounded time, and returns its id with the
/// output so far, and how it ended if it did. Read on from `output`.
#[utoipa::path(post, path = "/v1/sandboxes/{id}/run", params(("id" = String, Path)),
    request_body = RunExec, responses((status = 200, body = Output)))]
fn run_exec() {}

#[utoipa::path(get, path = "/v1/sandboxes/{id}/execs/{eid}",
    params(("id" = String, Path), ("eid" = u64, Path)), responses((status = 200, body = Exec)))]
fn get_exec() {}

/// What the process wrote after the offsets given, and how it ended once
/// it has. With nothing new, holds the request up to `wait_ms`.
#[utoipa::path(get, path = "/v1/sandboxes/{id}/execs/{eid}/output",
    params(("id" = String, Path), ("eid" = u64, Path), OutputQuery),
    responses((status = 200, body = Output)))]
fn exec_output() {}

/// Ends the process: SIGTERM to its process group, SIGKILL after a grace
/// period. The sandbox stays up.
#[utoipa::path(post, path = "/v1/sandboxes/{id}/execs/{eid}/signal",
    params(("id" = String, Path), ("eid" = u64, Path)), request_body = SignalExec,
    responses((status = 200, body = Signalled)))]
fn signal_exec() {}

/// Reads a file, lists a directory, or sends a path as tar.
#[utoipa::path(get, path = "/v1/sandboxes/{id}/files", params(("id" = String, Path), FilesQuery),
    responses((status = 200, description = "`format=content`", body = FileContent),
        (status = "2XX", description = "`format=list`", body = FileList),
        (status = "default", description = "`format=tar`", content_type = "application/x-tar")))]
fn get_files() {}

/// Writes the body as one file, or unpacks it as tar under the path.
#[utoipa::path(put, path = "/v1/sandboxes/{id}/files", params(("id" = String, Path), FilesQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses((status = 200, description = "a file", body = FileWritten),
        (status = "2XX", description = "`format=tar`", body = TarSummary)))]
fn put_files() {}

/// Removes a file or a directory with what is under it.
#[utoipa::path(delete, path = "/v1/sandboxes/{id}/files", params(("id" = String, Path), FilesQuery),
    responses((status = 200, body = FileRemoved)))]
fn delete_files() {}

/// The end of the guest's console or of the supervisor's log, as text.
#[utoipa::path(get, path = "/v1/sandboxes/{id}/logs", params(("id" = String, Path), LogsQuery),
    responses((status = 200, content_type = "text/plain", body = String)))]
fn get_logs() {}

/// The bundled image and the images built here.
#[utoipa::path(get, path = "/v1/images", responses((status = 200, body = ImageList)))]
fn list_images() {}

/// Pulls an image and builds its root image, unless it is built already.
/// It can take a minute: an image is downloaded whole.
#[utoipa::path(post, path = "/v1/images", request_body = PullImage,
    responses((status = 200, body = ImageInfo), (status = "4XX", body = ErrorBody),
        (status = "5XX", body = ErrorBody)))]
fn pull_image() {}

/// Removes a built image by its id, digest or a reference it was pulled as.
/// One a sandbox boots from is refused with `conflict`.
#[utoipa::path(delete, path = "/v1/images/{id}", params(("id" = String, Path)),
    responses((status = 200, body = ImageInfo), (status = 409, body = ErrorBody),
        (status = 404, body = ErrorBody)))]
fn delete_image() {}

/// The daemon's version, the host's capacity and what running sandboxes
/// hold of it, and its health.
#[utoipa::path(get, path = "/v1/node", responses((status = 200, body = Node)))]
fn get_node() {}

/// Asks the daemon to exit. Sandboxes keep running, and the next daemon
/// adopts them. A newer client sends this to an older daemon.
#[utoipa::path(post, path = "/v1/node/exit", responses((status = 202)))]
fn node_exit() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checked_in_document_is_the_one_the_types_make() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/openapi.json");
        let made = document();
        if std::env::var_os("ENCLO_WRITE_OPENAPI").is_some() {
            std::fs::write(path, &made).unwrap();
        }
        let checked_in = std::fs::read_to_string(path).unwrap_or_default();
        assert!(
            checked_in == made,
            "{path} is stale. Write it again with ENCLO_WRITE_OPENAPI=1 cargo test -p enclo-api"
        );
    }

    #[test]
    fn the_document_is_openapi_3_1() {
        let doc: serde_json::Value = serde_json::from_str(&document()).unwrap();
        assert!(doc["openapi"].as_str().unwrap().starts_with("3.1"));
    }

    #[test]
    fn every_error_code_is_in_the_document() {
        let doc: serde_json::Value = serde_json::from_str(&document()).unwrap();
        let codes = &doc["components"]["schemas"]["ErrorCode"]["enum"];
        for code in ErrorCode::ALL {
            assert!(
                codes.as_array().unwrap().iter().any(|c| c == code.as_str()),
                "{code:?}"
            );
        }
    }
}
