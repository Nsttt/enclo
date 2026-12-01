//! The daemon's state store: `state.db`, SQLite in WAL mode with one
//! writer.
//!
//! The database records intent and last known state. The shim is the truth
//! about whether a VM is alive, and the daemon's reconciler closes the gap,
//! so nothing here looks at a process or a file other than the database.
//!
//! - [`Store::open`] opens the file, turns on WAL and foreign keys, and
//!   applies the migrations in [`schema`] that the file has not had. Before
//!   it applies one to a database that has data, it copies the database to
//!   `state.db.v<N>.bak`, `N` being the version it had.
//! - The rest are the queries the daemon makes: rows of the fixed project,
//!   node, policies and images, sandboxes with a compare-and-swap on their
//!   state, execs, and events.
//!
//! One writer means one [`Store`] per database, and the daemon holds the
//! only one behind a mutex. Two daemons on one home are kept apart by the
//! daemon's own lock, not here.
//!
//! What this crate leaves out: what a state means and which transitions are
//! allowed, which is the daemon's. A state is a string here.

pub mod schema;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;

/// The one project of milestones 1 and 2.
pub const PROJECT: &str = "prj_default";
/// The one node of a host.
pub const NODE: &str = "node_local";

/// How long events are kept, in days: exec events for a week and the rest
/// for 90 days.
pub const EXEC_EVENT_DAYS: i64 = 7;
pub const EVENT_DAYS: i64 = 90;

/// The state store. See the top of the file.
pub struct Store {
    conn: Connection,
    path: PathBuf,
}

/// A row of `sandbox`.
#[derive(Clone, Debug, PartialEq)]
pub struct SandboxRow {
    pub id: String,
    pub name: Option<String>,
    pub state: String,
    pub reason: Option<String>,
    /// What was asked for, as the daemon writes it.
    pub spec: Value,
    pub image_id: String,
    pub policy_id: String,
    pub shim_version: Option<String>,
    /// Unix seconds. `None` for a sandbox with no time to live.
    pub expires_at: Option<i64>,
    pub created_at: i64,
    pub state_changed_at: i64,
}

/// A row of `exec`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecRow {
    pub sandbox_id: String,
    pub number: u64,
    pub argv: Vec<String>,
    pub state: String,
    pub exit_code: Option<i32>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

/// A row of `event`.
#[derive(Clone, Debug, PartialEq)]
pub struct EventRow {
    pub id: i64,
    pub kind: String,
    pub resource_id: Option<String>,
    pub detail: Value,
    pub at: i64,
}

impl Store {
    /// Opens or creates the database at `path` and brings its schema up to
    /// date. The directory must exist.
    pub fn open(path: &Path) -> Result<Store> {
        Store::open_with(path, schema::MIGRATIONS)
    }

    fn open_with(path: &Path, migrations: &[&str]) -> Result<Store> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let mut store = Store {
            conn,
            path: path.to_owned(),
        };
        store.migrate(migrations)?;
        Ok(store)
    }

    /// The schema version the database is at.
    pub fn version(&self) -> Result<usize> {
        let version: i64 = self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        Ok(version as usize)
    }

    fn migrate(&mut self, migrations: &[&str]) -> Result<()> {
        let at = self.version()?;
        let latest = migrations.len();
        if at > latest {
            bail!(
                "{} is at schema version {at}, and this enclo knows {latest}. A newer enclo wrote \
                 it: run that one, or move the file aside to start again",
                self.path.display()
            );
        }
        if at == latest {
            return Ok(());
        }
        if at > 0 {
            self.backup(at)?;
        }
        for (index, sql) in migrations.iter().enumerate().skip(at) {
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)
                .with_context(|| format!("applying migration {}", index + 1))?;
            tx.pragma_update(None, "user_version", (index + 1) as i64)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Copies the database as it is to `state.db.v<version>.bak` beside it.
    fn backup(&self, version: usize) -> Result<PathBuf> {
        let mut name = self.path.file_name().unwrap_or_default().to_owned();
        name.push(format!(".v{version}.bak"));
        let to = self.path.with_file_name(name);
        // VACUUM INTO refuses a file that exists, and a backup of the same
        // version is the same data.
        let _ = fs::remove_file(&to);
        self.conn
            .execute("VACUUM INTO ?1", params![to.to_string_lossy()])
            .with_context(|| format!("copying the database to {}", to.display()))?;
        Ok(to)
    }

    /// Writes the fixed rows: the project, this node, the two instance
    /// policies there are and the images there are. Safe to run at every
    /// start. The node's version and capacity are updated.
    pub fn seed(&self, version: &str, capacity: &Value, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO project (id, name, created_at) VALUES (?1, 'default', ?2)",
            params![PROJECT, now],
        )?;
        self.conn.execute(
            "INSERT INTO node (id, name, version, capacity, started_at) VALUES (?1, 'local', ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET version = ?2, capacity = ?3, started_at = ?4",
            params![NODE, version, capacity.to_string(), now],
        )?;
        Ok(())
    }

    /// Makes sure an instance policy with this id and name exists.
    pub fn ensure_policy(&self, id: &str, name: &str, default_action: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO network_policy (id, project_id, name, default_action)
             VALUES (?1, NULL, ?2, ?3)",
            params![id, name, default_action],
        )?;
        Ok(())
    }

    /// Makes sure an image with this id exists.
    pub fn ensure_image(
        &self,
        id: &str,
        digest: &str,
        arch: &str,
        name: &str,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO image (id, node_id, digest, arch, name, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, NODE, digest, arch, name, now],
        )?;
        Ok(())
    }

    /// Deletes an image's row. One a sandbox row names stays: the foreign
    /// key refuses it.
    pub fn delete_image(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM image WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn insert_sandbox(&self, row: &SandboxRow) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO sandbox (id, project_id, node_id, image_id, policy_id, name, state,
                 reason, spec, shim_version, expires_at, created_at, state_changed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    row.id,
                    PROJECT,
                    NODE,
                    row.image_id,
                    row.policy_id,
                    row.name,
                    row.state,
                    row.reason,
                    row.spec.to_string(),
                    row.shim_version,
                    row.expires_at,
                    row.created_at,
                    row.state_changed_at,
                ],
            )
            .with_context(|| format!("recording sandbox {}", row.id))?;
        Ok(())
    }

    pub fn sandbox(&self, id: &str) -> Result<Option<SandboxRow>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {SANDBOX_COLUMNS} FROM sandbox WHERE id = ?1"),
                params![id],
                sandbox_row,
            )
            .optional()?)
    }

    /// Every sandbox, oldest first.
    pub fn sandboxes(&self) -> Result<Vec<SandboxRow>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {SANDBOX_COLUMNS} FROM sandbox ORDER BY created_at, id"
        ))?;
        let rows = stmt.query_map([], sandbox_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Moves a sandbox to `to`, with `reason`, if its state is one of
    /// `from`, or whatever it is when `from` is empty. Returns whether it
    /// moved. Two callers cannot both move a row out of the same state.
    pub fn set_state(
        &self,
        id: &str,
        from: &[&str],
        to: &str,
        reason: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        let changed = if from.is_empty() {
            self.conn.execute(
                "UPDATE sandbox SET state = ?2, reason = ?3, state_changed_at = ?4 WHERE id = ?1",
                params![id, to, reason, now],
            )?
        } else {
            let list = from
                .iter()
                .map(|s| format!("'{}'", s.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(",");
            self.conn.execute(
                &format!(
                    "UPDATE sandbox SET state = ?2, reason = ?3, state_changed_at = ?4
                     WHERE id = ?1 AND state IN ({list})"
                ),
                params![id, to, reason, now],
            )?
        };
        Ok(changed == 1)
    }

    /// Replaces what was asked for, and the deadline that comes with it.
    pub fn set_spec(&self, id: &str, spec: &Value, expires_at: Option<i64>) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE sandbox SET spec = ?2, expires_at = ?3 WHERE id = ?1",
            params![id, spec.to_string(), expires_at],
        )?;
        Ok(changed == 1)
    }

    pub fn set_shim_version(&self, id: &str, version: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE sandbox SET shim_version = ?2 WHERE id = ?1",
            params![id, version],
        )?;
        Ok(())
    }

    /// Removes a sandbox's row and its execs'. Returns whether there was one.
    pub fn delete_sandbox(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM sandbox WHERE id = ?1", params![id])?
            == 1)
    }

    pub fn insert_exec(&self, row: &ExecRow) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO exec (id, sandbox_id, number, argv, state, exit_code,
             started_at, ended_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                exec_id(&row.sandbox_id, row.number),
                row.sandbox_id,
                row.number as i64,
                Value::from(row.argv.clone()).to_string(),
                row.state,
                row.exit_code,
                row.started_at,
                row.ended_at,
            ],
        )?;
        Ok(())
    }

    /// Records how an exec ended. Does nothing for an exec with no row, or
    /// one that has ended already.
    pub fn end_exec(
        &self,
        sandbox: &str,
        number: u64,
        state: &str,
        exit_code: i32,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE exec SET state = ?2, exit_code = ?3, ended_at = ?4
             WHERE id = ?1 AND ended_at IS NULL",
            params![exec_id(sandbox, number), state, exit_code, now],
        )?;
        Ok(())
    }

    pub fn exec(&self, sandbox: &str, number: u64) -> Result<Option<ExecRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT sandbox_id, number, argv, state, exit_code, started_at, ended_at
                 FROM exec WHERE id = ?1",
                params![exec_id(sandbox, number)],
                exec_row,
            )
            .optional()?)
    }

    /// Appends an event.
    pub fn event(
        &self,
        kind: &str,
        resource: Option<&str>,
        detail: &Value,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO event (project_id, type, resource_id, detail, at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![PROJECT, kind, resource, detail.to_string(), now],
        )?;
        Ok(())
    }

    /// The last `limit` events, oldest first, of one resource or of all.
    pub fn events(&self, resource: Option<&str>, limit: usize) -> Result<Vec<EventRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, type, resource_id, detail, at FROM event
             WHERE ?1 IS NULL OR resource_id = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![resource, limit as i64], |row| {
            Ok(EventRow {
                id: row.get(0)?,
                kind: row.get(1)?,
                resource_id: row.get(2)?,
                detail: json_column(row, 3)?,
                at: row.get(4)?,
            })
        })?;
        let mut events: Vec<EventRow> = rows.collect::<rusqlite::Result<_>>()?;
        events.reverse();
        Ok(events)
    }

    /// Removes events past their age: exec events after
    /// [`EXEC_EVENT_DAYS`], the rest after [`EVENT_DAYS`]. Returns how many.
    pub fn prune_events(&self, now: i64) -> Result<usize> {
        let day = 86_400;
        Ok(self.conn.execute(
            "DELETE FROM event WHERE (type LIKE 'exec.%' AND at < ?1) OR at < ?2",
            params![now - EXEC_EVENT_DAYS * day, now - EVENT_DAYS * day],
        )?)
    }
}

/// The id of an exec's row: the sandbox's id and the exec's number.
pub fn exec_id(sandbox: &str, number: u64) -> String {
    format!("{sandbox}.{number}")
}

const SANDBOX_COLUMNS: &str = "id, name, state, reason, spec, image_id, policy_id, shim_version, \
                               expires_at, created_at, state_changed_at";

fn sandbox_row(row: &Row) -> rusqlite::Result<SandboxRow> {
    Ok(SandboxRow {
        id: row.get(0)?,
        name: row.get(1)?,
        state: row.get(2)?,
        reason: row.get(3)?,
        spec: json_column(row, 4)?,
        image_id: row.get(5)?,
        policy_id: row.get(6)?,
        shim_version: row.get(7)?,
        expires_at: row.get(8)?,
        created_at: row.get(9)?,
        state_changed_at: row.get(10)?,
    })
}

fn exec_row(row: &Row) -> rusqlite::Result<ExecRow> {
    let argv: Value = json_column(row, 2)?;
    Ok(ExecRow {
        sandbox_id: row.get(0)?,
        number: row.get::<_, i64>(1)? as u64,
        argv: argv
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        state: row.get(3)?,
        exit_code: row.get(4)?,
        started_at: row.get(5)?,
        ended_at: row.get(6)?,
    })
}

fn json_column(row: &Row, index: usize) -> rusqlite::Result<Value> {
    let text: String = row.get(index)?;
    serde_json::from_str(&text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(e))
    })
}

#[cfg(test)]
mod tests;
