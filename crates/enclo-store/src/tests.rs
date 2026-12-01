use std::path::PathBuf;

use serde_json::json;

use super::*;

/// A directory under the system's temporary one that removes itself.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let path =
            std::env::temp_dir().join(format!("enclo-store-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Dir(path)
    }

    fn db(&self) -> PathBuf {
        self.0.join("state.db")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seeded(dir: &Dir) -> Store {
    let store = Store::open(&dir.db()).unwrap();
    store.seed("0.3.0", &json!({"cpus": 8}), 100).unwrap();
    store
        .ensure_policy("pol_public", "public", "allow")
        .unwrap();
    store
        .ensure_image("img_one", "sha256:one", "arm64", "alpine", 100)
        .unwrap();
    store
}

fn row(id: &str, name: Option<&str>) -> SandboxRow {
    SandboxRow {
        id: id.to_owned(),
        name: name.map(str::to_owned),
        state: "creating".to_owned(),
        reason: None,
        spec: json!({"cpus": 2}),
        image_id: "img_one".to_owned(),
        policy_id: "pol_public".to_owned(),
        shim_version: None,
        expires_at: Some(500),
        created_at: 100,
        state_changed_at: 100,
    }
}

#[test]
fn a_new_database_gets_every_migration_and_uses_wal() {
    let dir = Dir::new("fresh");
    let store = Store::open(&dir.db()).unwrap();
    assert_eq!(store.version().unwrap(), schema::MIGRATIONS.len());
    let mode: String = store
        .conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
}

#[test]
fn opening_again_changes_nothing_and_makes_no_backup() {
    let dir = Dir::new("again");
    let store = seeded(&dir);
    store.insert_sandbox(&row("sb_one", None)).unwrap();
    drop(store);
    let store = Store::open(&dir.db()).unwrap();
    assert_eq!(store.sandboxes().unwrap().len(), 1);
    let backups = fs::read_dir(&dir.0)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".bak")
        })
        .count();
    assert_eq!(backups, 0);
}

#[test]
fn a_database_from_an_older_schema_is_copied_before_it_is_migrated() {
    let dir = Dir::new("older");
    let store = seeded(&dir);
    store.insert_sandbox(&row("sb_one", None)).unwrap();
    drop(store);
    let mut next = schema::MIGRATIONS.to_vec();
    next.push("CREATE TABLE later (x);");
    let store = Store::open_with(&dir.db(), &next).unwrap();
    assert_eq!(store.version().unwrap(), next.len());
    let copy = Connection::open(dir.0.join(format!("state.db.v{}.bak", next.len() - 1))).unwrap();
    let count: i64 = copy
        .query_row("SELECT count(*) FROM sandbox", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn a_database_from_a_newer_enclo_is_refused() {
    let dir = Dir::new("newer");
    let store = Store::open(&dir.db()).unwrap();
    store
        .conn
        .execute_batch("PRAGMA user_version = 99;")
        .unwrap();
    drop(store);
    let err = Store::open(&dir.db()).err().unwrap();
    assert!(format!("{err:#}").contains("newer enclo"), "{err:#}");
}

#[test]
fn seeding_twice_keeps_one_row_of_each_and_updates_the_node() {
    let dir = Dir::new("seed");
    let store = seeded(&dir);
    store.seed("0.4.0", &json!({"cpus": 4}), 200).unwrap();
    store
        .ensure_policy("pol_public", "public", "allow")
        .unwrap();
    let (version, started): (String, i64) = store
        .conn
        .query_row("SELECT version, started_at FROM node", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!((version.as_str(), started), ("0.4.0", 200));
    let policies: i64 = store
        .conn
        .query_row("SELECT count(*) FROM network_policy", [], |row| row.get(0))
        .unwrap();
    assert_eq!(policies, 1);
}

#[test]
fn a_sandbox_row_reads_back_as_it_was_written() {
    let dir = Dir::new("roundtrip");
    let store = seeded(&dir);
    let written = row("sb_one", Some("dev"));
    store.insert_sandbox(&written).unwrap();
    assert_eq!(store.sandbox("sb_one").unwrap(), Some(written));
    assert_eq!(store.sandbox("sb_two").unwrap(), None);
}

#[test]
fn two_sandboxes_cannot_share_a_name_and_any_number_can_have_none() {
    let dir = Dir::new("names");
    let store = seeded(&dir);
    store.insert_sandbox(&row("sb_one", Some("dev"))).unwrap();
    assert!(store.insert_sandbox(&row("sb_two", Some("dev"))).is_err());
    store.insert_sandbox(&row("sb_three", None)).unwrap();
    store.insert_sandbox(&row("sb_four", None)).unwrap();
}

#[test]
fn a_sandbox_must_name_an_image_and_a_policy_that_exist() {
    let dir = Dir::new("keys");
    let store = seeded(&dir);
    let mut bad = row("sb_one", None);
    bad.policy_id = "pol_nothing".to_owned();
    assert!(store.insert_sandbox(&bad).is_err());
}

#[test]
fn a_state_moves_only_from_the_states_it_is_allowed_to_leave() {
    let dir = Dir::new("cas");
    let store = seeded(&dir);
    store.insert_sandbox(&row("sb_one", None)).unwrap();
    assert!(
        store
            .set_state("sb_one", &["creating"], "running", None, 150)
            .unwrap()
    );
    // The second caller finds the row moved already.
    assert!(
        !store
            .set_state("sb_one", &["creating"], "failed", Some("x"), 151)
            .unwrap()
    );
    assert!(
        store
            .set_state("sb_one", &[], "failed", Some("host_restarted"), 160)
            .unwrap()
    );
    let read = store.sandbox("sb_one").unwrap().unwrap();
    assert_eq!(
        (
            read.state.as_str(),
            read.reason.as_deref(),
            read.state_changed_at
        ),
        ("failed", Some("host_restarted"), 160)
    );
}

#[test]
fn removing_a_sandbox_removes_its_execs() {
    let dir = Dir::new("cascade");
    let store = seeded(&dir);
    store.insert_sandbox(&row("sb_one", None)).unwrap();
    let exec = ExecRow {
        sandbox_id: "sb_one".to_owned(),
        number: 3,
        argv: vec!["ls".to_owned()],
        state: "running".to_owned(),
        exit_code: None,
        started_at: 120,
        ended_at: None,
    };
    store.insert_exec(&exec).unwrap();
    store.end_exec("sb_one", 3, "exited", 0, 130).unwrap();
    // A second end is the first one's.
    store.end_exec("sb_one", 3, "exited", 9, 140).unwrap();
    let read = store.exec("sb_one", 3).unwrap().unwrap();
    assert_eq!((read.exit_code, read.ended_at), (Some(0), Some(130)));
    assert!(store.delete_sandbox("sb_one").unwrap());
    assert_eq!(store.exec("sb_one", 3).unwrap(), None);
    assert!(!store.delete_sandbox("sb_one").unwrap());
}

#[test]
fn events_are_read_in_order_and_pruned_by_age_and_kind() {
    let dir = Dir::new("events");
    let store = seeded(&dir);
    let day = 86_400;
    let now = 1000 * day;
    store
        .event(
            "sandbox.created",
            Some("sb_one"),
            &json!({}),
            now - 30 * day,
        )
        .unwrap();
    store
        .event(
            "exec.started",
            Some("sb_one"),
            &json!({"exec": 1}),
            now - 30 * day,
        )
        .unwrap();
    store
        .event(
            "sandbox.removed",
            Some("sb_two"),
            &json!({}),
            now - 100 * day,
        )
        .unwrap();
    store
        .event("exec.started", Some("sb_one"), &json!({}), now)
        .unwrap();
    assert_eq!(store.prune_events(now).unwrap(), 2);
    let kinds: Vec<String> = store
        .events(Some("sb_one"), 10)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(kinds, ["sandbox.created", "exec.started"]);
}
