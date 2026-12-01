//! The query strings of `/v1`. The daemon parses them with these types, and
//! the OpenAPI document describes them from the same ones.

use serde::{Deserialize, Serialize};
use utoipa::IntoParams;

/// `POST /v1/sandboxes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct CreateQuery {
    /// `false` returns at once with the sandbox in `creating`. By default
    /// the call returns when it is `running` or has failed.
    pub wait: Option<bool>,
    /// `false` makes the sandbox and leaves it `stopped`, to boot on its
    /// first command. The interim command's `enclo new` asks for that.
    pub start: Option<bool>,
}

/// `GET /v1/sandboxes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ListQuery {
    /// Only sandboxes in this state.
    pub state: Option<String>,
    /// Only sandboxes with this label, as `key=value`.
    pub label: Option<String>,
}

/// `DELETE /v1/sandboxes/{id}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct DeleteQuery {
    /// Remove it even while commands run in it.
    pub force: Option<bool>,
}

/// `GET /v1/sandboxes/{id}/execs`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ExecsQuery {
    /// Only the execs that run now.
    pub running: Option<bool>,
}

/// `GET .../execs/{eid}/output`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct OutputQuery {
    /// Where to start in stdout. Default 0.
    pub stdout: Option<u64>,
    /// Where to start in stderr. Default 0.
    pub stderr: Option<u64>,
    /// With nothing new to return, how long to hold the request. Default 0,
    /// at most 60000.
    pub wait_ms: Option<u64>,
    /// The most bytes of each stream to return. Default 1 MiB.
    pub max_bytes: Option<u64>,
    /// With more than `max_bytes` to return, keep the start and the end and
    /// leave out the middle, and ask next from the end. By default the
    /// first `max_bytes` are returned, and `next` is just past them.
    pub ends: Option<bool>,
    /// Hold the request until the process ends or `wait_ms` passes, not
    /// only until there is new output.
    pub until_exit: Option<bool>,
}

/// `GET`, `PUT` and `DELETE .../files`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct FilesQuery {
    /// An absolute path in the sandbox.
    pub path: String,
    /// `content`, the default, for one file. `list` for a directory's
    /// entries. `tar` for a tar stream: of the path on `GET`, and to unpack
    /// under the path on `PUT`, merged over what is there.
    pub format: Option<String>,
    /// On `GET` of a file, the most bytes to return. Default 256 KiB, at
    /// most 5 MiB.
    pub max_bytes: Option<u64>,
}

/// `GET .../logs`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct LogsQuery {
    /// `console`, the default, for the guest's console, or `shim` for what
    /// the supervisor and the VM process said. The network decision log
    /// arrives with network policies.
    pub source: Option<String>,
    /// Only the last this many bytes. Default 64 KiB.
    pub tail_bytes: Option<u64>,
}
