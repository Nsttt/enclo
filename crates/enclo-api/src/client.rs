//! A blocking client of `/v1` on a Unix socket.
//!
//! One request per connection, which on a local socket costs a few tens of
//! microseconds and keeps the client free of any connection state: the MCP
//! server calls from many threads at once. A failure the daemon reports
//! comes back as an `anyhow::Error` carrying its code, made with
//! [`coded`] or [`coded_retry`], so a caller reads it with `code_of` and
//! `is_retry` as it would an error made in its own process.
//!
//! Getting a client is [`crate::connect`]'s job: it finds the socket and
//! starts the daemon when nothing answers there.
//!
//! What this file leaves out: the SSH and TLS transports of milestones 2
//! and 3, which carry the same requests.

use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{Code, coded, coded_retry};
use crate::http::{ChunkedWriter, Response, encode, write_head};
use crate::query::OutputQuery;
use crate::transport::{Conn, Endpoint, Ssh};
use crate::types::*;

/// How long a connect may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a reply may take. The longest a route holds a request is a
/// create's boot or a stop's shutdown, both well under this.
const REPLY_TIMEOUT: Duration = Duration::from_secs(300);
/// The largest JSON reply read.
const MAX_JSON: usize = 64 * 1024 * 1024;

/// A response whose body is a stream, such as a tar archive.
pub type Stream = Response<BufReader<Conn>>;

/// One daemon, on this machine or reached over SSH.
#[derive(Clone, Debug)]
pub struct Client {
    endpoint: Endpoint,
}

/// A request body.
pub enum Body<'a> {
    None,
    Json(Vec<u8>),
    Bytes(&'a [u8], &'static str),
}

impl Client {
    /// The daemon listening on the socket `name` in `dir`.
    pub fn at(dir: &Path, name: &str) -> Client {
        Client {
            endpoint: Endpoint::Unix {
                dir: dir.to_owned(),
                name: name.to_owned(),
            },
        }
    }

    /// The daemon a host's `enclo dial-stdio` reaches, over SSH.
    pub fn ssh(target: Ssh) -> Client {
        Client {
            endpoint: Endpoint::Ssh(target),
        }
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The socket of a local daemon. For a daemon over SSH, the
    /// destination, for messages.
    pub fn socket(&self) -> PathBuf {
        match &self.endpoint {
            Endpoint::Unix { dir, name } => dir.join(name),
            Endpoint::Ssh(ssh) => PathBuf::from(format!("ssh://{}", ssh.destination)),
        }
    }

    /// A connection, or `None` when nothing listens. Over SSH there is
    /// always one, and a daemon that is not there shows in the reply.
    pub fn open(&self) -> Result<Option<Conn>> {
        match &self.endpoint {
            Endpoint::Unix { dir, name } => {
                let stream = crate::unix::connect(dir, name, CONNECT_TIMEOUT)
                    .with_context(|| format!("connecting to {}", self.endpoint.describe()))?;
                stream
                    .map(|stream| Conn::unix(stream, REPLY_TIMEOUT))
                    .transpose()
                    .map_err(anyhow::Error::from)
            }
            Endpoint::Ssh(ssh) => Conn::ssh(ssh).map(Some),
        }
    }

    fn connected(&self) -> Result<Conn> {
        self.open()?.ok_or_else(|| {
            coded_retry(
                Code::Unavailable,
                format!(
                    "the enclo daemon is not running at {}",
                    self.endpoint.describe()
                ),
            )
        })
    }

    /// A reply that did not come over SSH says what `ssh` said.
    fn read_reply(&self, conn: Conn, method: &str, target: &str) -> Result<Stream> {
        let said = conn.said();
        match Response::read(BufReader::new(conn)) {
            Ok(response) => Ok(response),
            Err(err) => {
                let said = said.and_then(|said| said.text());
                let err = anyhow::Error::from(err).context(format!("{method} {target}"));
                Err(match said {
                    Some(said) => coded_retry(
                        Code::Unavailable,
                        format!("{} did not answer: {said}", self.endpoint.describe()),
                    )
                    .context(format!("{err:#}")),
                    None => err,
                })
            }
        }
    }

    /// Sends one request and reads the head of its response.
    pub fn send(&self, method: &str, target: &str, body: Body) -> Result<Stream> {
        let mut stream = self.connected()?;
        let (bytes, kind): (&[u8], Option<&str>) = match &body {
            Body::None => (&[], None),
            Body::Json(bytes) => (bytes, Some("application/json")),
            Body::Bytes(bytes, kind) => (bytes, Some(kind)),
        };
        let mut headers = vec![("Content-Length", bytes.len().to_string())];
        if let Some(kind) = kind {
            headers.push(("Content-Type", kind.to_owned()));
        }
        write_head(&mut stream, method, target, &headers)?;
        stream.write_all(bytes)?;
        stream.flush()?;
        self.read_reply(stream, method, target)
    }

    /// Sends a request whose body `write` makes as it goes, in chunks.
    pub fn send_stream(
        &self,
        method: &str,
        target: &str,
        content_type: &str,
        write: &mut dyn FnMut(&mut dyn Write) -> Result<()>,
    ) -> Result<Stream> {
        let mut stream = self.connected()?;
        write_head(
            &mut stream,
            method,
            target,
            &[
                ("Transfer-Encoding", "chunked".to_owned()),
                ("Content-Type", content_type.to_owned()),
            ],
        )?;
        let wrote = {
            let mut chunked =
                ChunkedWriter::new(std::io::BufWriter::with_capacity(256 * 1024, &mut stream));
            write(&mut chunked)
                .and_then(|()| chunked.finish().map(drop).map_err(anyhow::Error::from))
        };
        if let Err(err) = wrote {
            if !is_peer_gone(&err) {
                // This side failed. The daemon must not take a cut stream
                // for a whole one, so the connection is closed without the
                // last chunk.
                stream.shutdown_write();
                return Err(err);
            }
            // The daemon closed its end while this wrote, which it does
            // when it refused the request or the sandbox's side failed. Its
            // answer says why.
            return self.read_reply(stream, method, target).map_err(|_| err);
        }
        self.read_reply(stream, method, target)
    }

    /// Sends a request and reads its JSON reply, or the error in it.
    pub fn call<T: DeserializeOwned>(&self, method: &str, target: &str, body: Body) -> Result<T> {
        let response = self.send(method, target, body)?;
        json_of(response)
    }

    fn json<T: DeserializeOwned>(
        &self,
        method: &str,
        target: &str,
        body: &impl Serialize,
    ) -> Result<T> {
        self.call(method, target, Body::Json(serde_json::to_vec(body)?))
    }

    fn sandbox_path(id: &str) -> String {
        format!("/v1/sandboxes/{}", encode(id))
    }

    pub fn node(&self) -> Result<Node> {
        self.call("GET", "/v1/node", Body::None)
    }

    /// Asks the daemon to exit, leaving its sandboxes running.
    pub fn exit(&self) -> Result<()> {
        no_content(self.send("POST", "/v1/node/exit", Body::None)?)
    }

    /// Creates a sandbox. With `start` it is booted, and with `wait` too the
    /// call returns once it runs.
    pub fn create(&self, request: &CreateSandbox, wait: bool, start: bool) -> Result<Sandbox> {
        let target = format!("/v1/sandboxes?wait={wait}&start={start}");
        self.json("POST", &target, request)
    }

    pub fn list(&self) -> Result<Vec<Sandbox>> {
        let list: SandboxList = self.call("GET", "/v1/sandboxes", Body::None)?;
        Ok(list.sandboxes)
    }

    /// A sandbox by id or name.
    pub fn get(&self, id: &str) -> Result<Sandbox> {
        self.call("GET", &Client::sandbox_path(id), Body::None)
    }

    /// Like [`Client::get`], with `None` for one that does not exist.
    pub fn find(&self, id: &str) -> Result<Option<Sandbox>> {
        match self.get(id) {
            Ok(sandbox) => Ok(Some(sandbox)),
            Err(err) if crate::error::code_of(&err) == Code::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn images(&self) -> Result<Vec<ImageInfo>> {
        let list: ImageList = self.call("GET", "/v1/images", Body::None)?;
        Ok(list.images)
    }

    /// Pulls an image and builds it, which can take a minute.
    pub fn pull_image(&self, image: &str) -> Result<ImageInfo> {
        self.json(
            "POST",
            "/v1/images",
            &PullImage {
                image: image.to_owned(),
            },
        )
    }

    pub fn remove_image(&self, id: &str) -> Result<ImageInfo> {
        self.call("DELETE", &format!("/v1/images/{}", encode(id)), Body::None)
    }

    pub fn delete(&self, id: &str, force: bool) -> Result<()> {
        let target = format!("{}?force={force}", Client::sandbox_path(id));
        no_content(self.send("DELETE", &target, Body::None)?)
    }

    pub fn patch(&self, id: &str, patch: &PatchSandbox) -> Result<Sandbox> {
        self.json("PATCH", &Client::sandbox_path(id), patch)
    }

    pub fn stop(&self, id: &str, request: &StopSandbox) -> Result<Stopped> {
        self.json(
            "POST",
            &format!("{}/stop", Client::sandbox_path(id)),
            request,
        )
    }

    pub fn start(&self, id: &str) -> Result<Sandbox> {
        self.call(
            "POST",
            &format!("{}/start", Client::sandbox_path(id)),
            Body::None,
        )
    }

    pub fn prune(&self, request: &PruneRequest) -> Result<PruneReport> {
        self.json("POST", "/v1/sandboxes/prune", request)
    }

    pub fn start_exec(&self, id: &str, request: &StartExec) -> Result<Exec> {
        self.json(
            "POST",
            &format!("{}/execs", Client::sandbox_path(id)),
            request,
        )
    }

    pub fn execs(&self, id: &str, running: bool) -> Result<Vec<Exec>> {
        let list: ExecList = self.call(
            "GET",
            &format!("{}/execs?running={running}", Client::sandbox_path(id)),
            Body::None,
        )?;
        Ok(list.execs)
    }

    pub fn run(&self, id: &str, request: &RunExec) -> Result<Output> {
        self.json(
            "POST",
            &format!("{}/run", Client::sandbox_path(id)),
            request,
        )
    }

    pub fn exec(&self, id: &str, exec: u64) -> Result<Exec> {
        self.call(
            "GET",
            &format!("{}/execs/{exec}", Client::sandbox_path(id)),
            Body::None,
        )
    }

    pub fn output(&self, id: &str, exec: u64, query: &OutputQuery) -> Result<Output> {
        let mut params = Vec::new();
        for (name, value) in [
            ("stdout", query.stdout),
            ("stderr", query.stderr),
            ("wait_ms", query.wait_ms),
            ("max_bytes", query.max_bytes),
        ] {
            if let Some(value) = value {
                params.push(format!("{name}={value}"));
            }
        }
        for (name, value) in [("ends", query.ends), ("until_exit", query.until_exit)] {
            if let Some(value) = value {
                params.push(format!("{name}={value}"));
            }
        }
        self.call(
            "GET",
            &format!(
                "{}/execs/{exec}/output?{}",
                Client::sandbox_path(id),
                params.join("&")
            ),
            Body::None,
        )
    }

    pub fn signal(&self, id: &str, exec: u64) -> Result<Signalled> {
        self.json(
            "POST",
            &format!("{}/execs/{exec}/signal", Client::sandbox_path(id)),
            &SignalExec::default(),
        )
    }

    fn files_target(id: &str, path: &str, format: &str, max_bytes: Option<u64>) -> String {
        let mut target = format!(
            "{}/files?path={}&format={format}",
            Client::sandbox_path(id),
            encode(path)
        );
        if let Some(max) = max_bytes {
            target.push_str(&format!("&max_bytes={max}"));
        }
        target
    }

    pub fn read_file(&self, id: &str, path: &str, max_bytes: u64) -> Result<FileContent> {
        self.call(
            "GET",
            &Client::files_target(id, path, "content", Some(max_bytes)),
            Body::None,
        )
    }

    pub fn list_files(&self, id: &str, path: &str) -> Result<FileList> {
        self.call(
            "GET",
            &Client::files_target(id, path, "list", None),
            Body::None,
        )
    }

    pub fn write_file(&self, id: &str, path: &str, content: &[u8]) -> Result<FileWritten> {
        self.call(
            "PUT",
            &Client::files_target(id, path, "content", None),
            Body::Bytes(content, "application/octet-stream"),
        )
    }

    pub fn delete_file(&self, id: &str, path: &str) -> Result<FileRemoved> {
        self.call(
            "DELETE",
            &Client::files_target(id, path, "content", None),
            Body::None,
        )
    }

    /// Unpacks the tar stream that `write` makes under `path`.
    pub fn put_tar(
        &self,
        id: &str,
        path: &str,
        write: &mut dyn FnMut(&mut dyn Write) -> Result<()>,
    ) -> Result<TarSummary> {
        let response = self.send_stream(
            "PUT",
            &Client::files_target(id, path, "tar", None),
            "application/x-tar",
            write,
        )?;
        json_of(response)
    }

    /// `path` as a tar stream. The caller reads it from the response body.
    pub fn get_tar(&self, id: &str, path: &str) -> Result<Stream> {
        let response = self.send(
            "GET",
            &Client::files_target(id, path, "tar", None),
            Body::None,
        )?;
        if response.status / 100 != 2 {
            return Err(error_of(response));
        }
        Ok(response)
    }

    pub fn logs(&self, id: &str, source: &str, tail_bytes: u64) -> Result<String> {
        let mut response = self.send(
            "GET",
            &format!(
                "{}/logs?source={}&tail_bytes={tail_bytes}",
                Client::sandbox_path(id),
                encode(source)
            ),
            Body::None,
        )?;
        if response.status / 100 != 2 {
            return Err(error_of(response));
        }
        let bytes = response.bytes(MAX_JSON)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Whether a write failed because the daemon closed the connection.
fn is_peer_gone(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            )
        })
    })
}

/// The JSON of a success, or the error of a failure.
fn json_of<T: DeserializeOwned>(mut response: Stream) -> Result<T> {
    if response.status / 100 != 2 {
        return Err(error_of(response));
    }
    let bytes = response.bytes(MAX_JSON)?;
    serde_json::from_slice(&bytes).map_err(|e| anyhow!("the daemon's reply did not parse: {e}"))
}

fn no_content(response: Stream) -> Result<()> {
    if response.status / 100 != 2 {
        return Err(error_of(response));
    }
    Ok(())
}

/// The error a failed response carries.
pub fn error_of<R: std::io::BufRead>(mut response: Response<R>) -> anyhow::Error {
    let status = response.status;
    let mut bytes = Vec::new();
    let _ = response.body().take(1 << 20).read_to_end(&mut bytes);
    match serde_json::from_slice::<ErrorBody>(&bytes) {
        Ok(body) => {
            let code = Code::parse(body.error.code.as_str()).unwrap_or(Code::Internal);
            if body.error.retry {
                coded_retry(code, body.error.message)
            } else {
                coded(code, body.error.message)
            }
        }
        Err(_) => coded(
            Code::Internal,
            format!(
                "the daemon answered {status}: {}",
                String::from_utf8_lossy(&bytes).trim()
            ),
        ),
    }
}
