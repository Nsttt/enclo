//! The tables, as a list of migrations.
//!
//! Migration `n` takes a database from `user_version` `n - 1` to `n`.
//! Migrations are forward-only: one is never edited once it has shipped,
//! and a change is a new one at the end of [`MIGRATIONS`].
//!
//! The first migration is the whole schema of
//! [the API document](../../../docs/design/05-control-plane-api.md#schema),
//! including the tables nothing writes yet, so a later milestone that starts
//! to use one adds no table under a running database. Columns the document
//! leaves out are timestamps, the state's reason, and the time a row last
//! changed state, which the reconciler compares against the host's boot.

/// Every migration, in order. The database's `user_version` is how many of
/// them it has had.
pub const MIGRATIONS: &[&str] = &[V1];

const V1: &str = "
CREATE TABLE project (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    quotas TEXT NOT NULL DEFAULT '{}',
    sandbox_defaults TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL
);

CREATE TABLE node (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    version TEXT NOT NULL,
    capacity TEXT NOT NULL DEFAULT '{}',
    started_at INTEGER NOT NULL
);

CREATE TABLE image (
    id TEXT PRIMARY KEY,
    node_id TEXT NOT NULL REFERENCES node(id),
    digest TEXT NOT NULL UNIQUE,
    arch TEXT NOT NULL,
    name TEXT,
    created_at INTEGER NOT NULL
);

-- A policy with no project is an instance policy.
CREATE TABLE network_policy (
    id TEXT PRIMARY KEY,
    project_id TEXT REFERENCES project(id),
    name TEXT NOT NULL,
    default_action TEXT NOT NULL,
    rules TEXT NOT NULL DEFAULT '[]'
);
CREATE UNIQUE INDEX network_policy_name ON network_policy(ifnull(project_id, ''), name);

CREATE TABLE token (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES project(id),
    role TEXT NOT NULL,
    hash BLOB NOT NULL UNIQUE,
    expires_at INTEGER,
    created_at INTEGER NOT NULL
);

CREATE TABLE snapshot (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES project(id),
    image_id TEXT NOT NULL REFERENCES image(id),
    name TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE sandbox (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES project(id),
    node_id TEXT NOT NULL REFERENCES node(id),
    image_id TEXT NOT NULL REFERENCES image(id),
    snapshot_id TEXT REFERENCES snapshot(id),
    policy_id TEXT NOT NULL REFERENCES network_policy(id),
    created_by TEXT REFERENCES token(id),
    name TEXT,
    state TEXT NOT NULL,
    reason TEXT,
    spec TEXT NOT NULL,
    shim_version TEXT,
    expires_at INTEGER,
    created_at INTEGER NOT NULL,
    state_changed_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX sandbox_name ON sandbox(project_id, name) WHERE name IS NOT NULL;

CREATE TABLE exec (
    id TEXT PRIMARY KEY,
    sandbox_id TEXT NOT NULL REFERENCES sandbox(id) ON DELETE CASCADE,
    number INTEGER NOT NULL,
    argv TEXT NOT NULL,
    state TEXT NOT NULL,
    exit_code INTEGER,
    started_at INTEGER NOT NULL,
    ended_at INTEGER
);

CREATE TABLE volume (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES project(id),
    node_id TEXT NOT NULL REFERENCES node(id),
    name TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE event (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL REFERENCES project(id),
    actor_token_id TEXT REFERENCES token(id),
    type TEXT NOT NULL,
    resource_id TEXT,
    detail TEXT NOT NULL DEFAULT '{}',
    at INTEGER NOT NULL
);
CREATE INDEX event_at ON event(at);

CREATE TABLE secret (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES project(id),
    name TEXT NOT NULL,
    ciphertext BLOB NOT NULL,
    hosts TEXT NOT NULL DEFAULT '[]',
    UNIQUE(project_id, name)
);
";
