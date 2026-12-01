//! `$ENCLO_HOME/config.json`: the defaults a person sets once, with
//! `enclo config`.
//!
//! ```json
//! {"sandbox": {"defaults": {"cpus": 2, "memory": "2048MiB", "idle_timeout": "15m"}},
//!  "session": {"base": "dev"},
//!  "prune": {"older_than": "14d"}}
//! ```
//!
//! Five keys, each optional: `sandbox.defaults.cpus`,
//! `sandbox.defaults.memory`, `sandbox.defaults.idle_timeout`,
//! `session.base` and `prune.older_than`. A setting in the environment wins
//! over the file, and a flag wins over both.
//!
//! Reading is strict about the tables it knows and lenient about the rest: a
//! top-level table it does not know is skipped, so a newer enclo's file
//! still loads, but a key it does not know inside a table it does is an
//! error naming the file and the key, since that is most likely a typo.
//! `set` and `unset` work on the file as it is, so `enclo config unset`
//! mends a file that no longer loads.

use std::env;
use std::fs;

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use crate::error::{Code, coded};
use crate::files;
use crate::home::Home;
use crate::store;
use crate::units;
use crate::vm;

pub const CPUS: &str = "sandbox.defaults.cpus";
pub const MEMORY: &str = "sandbox.defaults.memory";
pub const IDLE_TIMEOUT: &str = "sandbox.defaults.idle_timeout";
pub const BASE: &str = "session.base";
pub const PRUNE: &str = "prune.older_than";
/// Whether a sandbox may have the network policy `open`. Only this file
/// enables it: no API call can, and the MCP server never asks for it.
pub const OPEN: &str = "network.open";

/// Every key, in the order `enclo config` lists them.
pub const KEYS: [&str; 6] = [CPUS, MEMORY, IDLE_TIMEOUT, BASE, PRUNE, OPEN];

/// How old an unnamed session sandbox has to be for prune to remove it,
/// when nothing says otherwise.
pub const DEFAULT_PRUNE_DAYS: u64 = 14;

/// The settings of the file. `None` is a key the file does not set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub cpus: Option<u8>,
    pub memory_mib: Option<u32>,
    pub idle_timeout_secs: Option<u64>,
    pub base: Option<String>,
    pub prune_days: Option<u64>,
    pub open: Option<bool>,
}

impl Config {
    /// Whether the network policy `open` is enabled. Off unless the file
    /// says otherwise.
    pub fn open_enabled(&self) -> bool {
        self.open.unwrap_or(false)
    }
}

/// One line of `enclo config`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setting {
    pub key: &'static str,
    /// As it would be written, or `None` when nothing sets it.
    pub value: Option<String>,
    /// Where the value comes from: `env`, `config` or `default`.
    pub source: &'static str,
}

/// The file as JSON, or an empty object when there is none.
fn load_raw(home: &Home) -> Result<Map<String, Value>> {
    let path = home.config_file();
    let bytes = match files::read_capped(&path, 64 * 1024)
        .with_context(|| format!("reading {}", path.display()))?
    {
        Some(bytes) => bytes,
        None => return Ok(Map::new()),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(coded(
            Code::InvalidArgument,
            format!("{} is not a JSON object", path.display()),
        )),
        Err(e) => Err(coded(
            Code::InvalidArgument,
            format!("{} is not valid JSON: {e}", path.display()),
        )),
    }
}

/// Reads the file. A missing file is the defaults.
pub fn load(home: &Home) -> Result<Config> {
    let raw = load_raw(home)?;
    let path = home.config_file();
    let unknown = |key: String| {
        coded(
            Code::InvalidArgument,
            format!(
                "{} has a key enclo does not know, {key}. Remove it with `enclo config unset \
                 {key}`, or edit the file",
                path.display()
            ),
        )
    };
    let bad = |key: &str, why: String| {
        coded(
            Code::InvalidArgument,
            format!(
                "{} sets {key} to a value enclo cannot use: {why}",
                path.display()
            ),
        )
    };
    let mut config = Config::default();
    for (table, value) in &raw {
        let Some(entries) = value.as_object() else {
            if matches!(table.as_str(), "sandbox" | "session" | "prune" | "network") {
                return Err(bad(table, "it is not a table".to_owned()));
            }
            continue;
        };
        match table.as_str() {
            "sandbox" => {
                for (key, value) in entries {
                    if key != "defaults" {
                        return Err(unknown(format!("sandbox.{key}")));
                    }
                    let Some(defaults) = value.as_object() else {
                        return Err(bad("sandbox.defaults", "it is not a table".to_owned()));
                    };
                    for (key, value) in defaults {
                        let full = format!("sandbox.defaults.{key}");
                        match key.as_str() {
                            "cpus" => {
                                config.cpus = Some(
                                    parse_cpus(&text_of(value)).map_err(|why| bad(&full, why))?,
                                )
                            }
                            "memory" => {
                                config.memory_mib = Some(
                                    units::parse_memory_mib(&text_of(value))
                                        .map_err(|why| bad(&full, why))?,
                                )
                            }
                            "idle_timeout" => {
                                config.idle_timeout_secs = Some(
                                    units::parse_duration_secs(&text_of(value))
                                        .map_err(|why| bad(&full, why))?,
                                )
                            }
                            _ => return Err(unknown(full)),
                        }
                    }
                }
            }
            "session" => {
                for (key, value) in entries {
                    match key.as_str() {
                        "base" => {
                            config.base = Some(
                                value
                                    .as_str()
                                    .ok_or_else(|| bad(BASE, "it is not a string".to_owned()))?
                                    .to_owned(),
                            )
                        }
                        _ => return Err(unknown(format!("session.{key}"))),
                    }
                }
            }
            "prune" => {
                for (key, value) in entries {
                    match key.as_str() {
                        "older_than" => {
                            config.prune_days = Some(
                                units::parse_days(&text_of(value))
                                    .map_err(|why| bad(PRUNE, why))?,
                            )
                        }
                        _ => return Err(unknown(format!("prune.{key}"))),
                    }
                }
            }
            "network" => {
                for (key, value) in entries {
                    match key.as_str() {
                        "open" => {
                            config.open =
                                Some(parse_bool(&text_of(value)).map_err(|why| bad(OPEN, why))?)
                        }
                        _ => return Err(unknown(format!("network.{key}"))),
                    }
                }
            }
            // A table of a newer enclo, or of a person's own: not ours.
            _ => {}
        }
    }
    Ok(config)
}

/// A JSON value as the text a person would type: a number or a string.
fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn parse_bool(text: &str) -> Result<bool, String> {
    match text {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("{text:?} is not true or false")),
    }
}

fn parse_cpus(text: &str) -> Result<u8, String> {
    text.parse::<u8>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| format!("{text:?} is not a number of vCPUs"))
}

/// Where a key lives in the file.
fn path_of(key: &str) -> Option<&'static [&'static str]> {
    Some(match key {
        CPUS => &["sandbox", "defaults", "cpus"],
        MEMORY => &["sandbox", "defaults", "memory"],
        IDLE_TIMEOUT => &["sandbox", "defaults", "idle_timeout"],
        BASE => &["session", "base"],
        PRUNE => &["prune", "older_than"],
        OPEN => &["network", "open"],
        _ => return None,
    })
}

fn known(key: &str) -> Result<&'static [&'static str]> {
    path_of(key).ok_or_else(|| {
        coded(
            Code::NotSupported,
            format!(
                "enclo has no setting called {key:?}. The settings are {}",
                KEYS.join(", ")
            ),
        )
    })
}

/// Checks `value` for `key` and returns it as the file stores it.
/// `max_cpus` and `max_memory_mib` are the machine's limits. A base is
/// checked by the caller, which can resolve names.
pub fn normalise(key: &str, value: &str, max_cpus: u8, max_memory_mib: u32) -> Result<Value> {
    known(key)?;
    let invalid = |why: String| coded(Code::InvalidArgument, format!("{key}: {why}"));
    Ok(match key {
        CPUS => {
            let cpus = parse_cpus(value).map_err(invalid)?;
            store::check_cpus_within(cpus, max_cpus).map_err(|e| invalid(format!("{e:#}")))?;
            json!(cpus)
        }
        MEMORY => {
            let mib = units::parse_memory_mib(value).map_err(invalid)?;
            store::check_memory_within(mib, max_memory_mib)
                .map_err(|e| invalid(format!("{e:#}")))?;
            json!(units::show_memory_mib(mib))
        }
        IDLE_TIMEOUT => json!(units::show_duration_secs(
            units::parse_duration_secs(value).map_err(invalid)?
        )),
        PRUNE => json!(format!("{}d", units::parse_days(value).map_err(invalid)?)),
        OPEN => json!(parse_bool(value).map_err(invalid)?),
        _ => json!(value),
    })
}

/// Sets one key in the file, which is written whole. The value must have
/// been through [`normalise`].
pub fn set(home: &Home, key: &str, value: Value) -> Result<()> {
    let path = known(key)?;
    let mut raw = load_raw(home)?;
    let mut table = &mut raw;
    for part in &path[..path.len() - 1] {
        let entry = table
            .entry((*part).to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        table = entry.as_object_mut().expect("made an object above");
    }
    table.insert(path[path.len() - 1].to_owned(), value);
    save_raw(home, raw)
}

/// Removes one key from the file. Any key may be removed, a key enclo does
/// not know included, which is how a file that no longer loads is mended.
pub fn unset(home: &Home, key: &str) -> Result<()> {
    let mut raw = load_raw(home)?;
    let parts: Vec<&str> = key.split('.').collect();
    fn remove(table: &mut Map<String, Value>, parts: &[&str]) -> bool {
        match parts {
            [] => false,
            [last] => table.remove(*last).is_some(),
            [first, rest @ ..] => {
                let Some(Value::Object(inner)) = table.get_mut(*first) else {
                    return false;
                };
                let removed = remove(inner, rest);
                if inner.is_empty() {
                    table.remove(*first);
                }
                removed
            }
        }
    }
    if !remove(&mut raw, &parts) && path_of(key).is_none() {
        return Err(coded(
            Code::NotFound,
            format!(
                "{} has no {key}. The settings are {}",
                home.config_file().display(),
                KEYS.join(", ")
            ),
        ));
    }
    save_raw(home, raw)
}

fn save_raw(home: &Home, raw: Map<String, Value>) -> Result<()> {
    home.ensure()?;
    let path = home.config_file();
    let text = serde_json::to_string_pretty(&Value::Object(raw)).context("encoding the config")?;
    files::write_atomic(&path, format!("{text}\n").as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    // write_atomic leaves the mode to the umask: the file is the user's own.
    let _ = fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    Ok(())
}

/// The value a key has in `config`, as it would be written.
pub fn get(config: &Config, key: &str) -> Result<Option<String>> {
    known(key)?;
    Ok(match key {
        CPUS => config.cpus.map(|n| n.to_string()),
        MEMORY => config.memory_mib.map(units::show_memory_mib),
        IDLE_TIMEOUT => config.idle_timeout_secs.map(units::show_duration_secs),
        BASE => config.base.clone(),
        OPEN => config.open.map(|open| open.to_string()),
        _ => config.prune_days.map(|days| format!("{days}d")),
    })
}

/// Every key with the value that applies and where it comes from. `config`
/// is `None` when the file could not be read, and then only the
/// environment and the defaults are shown.
pub fn effective(config: Option<&Config>) -> Vec<Setting> {
    let from_env = |var: &str| env::var(var).ok().filter(|v| !v.is_empty());
    KEYS.iter()
        .map(|&key| {
            let env_value = match key {
                CPUS => from_env(store::CPUS_VAR),
                MEMORY => from_env(store::MEMORY_VAR).map(|mib| format!("{mib}MiB")),
                IDLE_TIMEOUT => from_env(vm::IDLE_TIMEOUT_VAR),
                _ => None,
            };
            if let Some(value) = env_value {
                return Setting {
                    key,
                    value: Some(value),
                    source: "env",
                };
            }
            if let Some(value) = config.and_then(|config| get(config, key).ok().flatten()) {
                return Setting {
                    key,
                    value: Some(value),
                    source: "config",
                };
            }
            let default = match key {
                CPUS => Some(store::DEFAULT_CPUS.min(store::max_cpus()).to_string()),
                MEMORY => Some(units::show_memory_mib(
                    store::DEFAULT_MEMORY_MIB.min(store::max_memory_mib()),
                )),
                IDLE_TIMEOUT => Some(units::show_duration_secs(vm::DEFAULT_IDLE_TIMEOUT_SECS)),
                PRUNE => Some(format!("{DEFAULT_PRUNE_DAYS}d")),
                OPEN => Some("false".to_owned()),
                _ => None,
            };
            Setting {
                key,
                value: default,
                source: "default",
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn home(name: &str) -> (TempDir, Home) {
        let tmp = TempDir::new(name);
        let home = Home::at(tmp.path());
        (tmp, home)
    }

    #[test]
    fn a_missing_file_is_the_defaults_and_set_and_unset_round_trip() {
        let (_tmp, home) = home("config-roundtrip");
        assert_eq!(load(&home).unwrap(), Config::default());
        set(&home, CPUS, normalise(CPUS, "1", 8, 8192).unwrap()).unwrap();
        set(&home, MEMORY, normalise(MEMORY, "1GiB", 8, 8192).unwrap()).unwrap();
        set(
            &home,
            IDLE_TIMEOUT,
            normalise(IDLE_TIMEOUT, "3600", 8, 8192).unwrap(),
        )
        .unwrap();
        set(&home, BASE, json!("dev")).unwrap();
        set(&home, PRUNE, normalise(PRUNE, "7", 8, 8192).unwrap()).unwrap();
        set(&home, OPEN, normalise(OPEN, "true", 8, 8192).unwrap()).unwrap();
        let config = load(&home).unwrap();
        assert_eq!(
            config,
            Config {
                cpus: Some(1),
                memory_mib: Some(1024),
                idle_timeout_secs: Some(3600),
                base: Some("dev".into()),
                prune_days: Some(7),
                open: Some(true),
            }
        );
        assert!(config.open_enabled() && !Config::default().open_enabled());
        let text = fs::read_to_string(home.config_file()).unwrap();
        assert!(text.contains("\"memory\": \"1024MiB\""), "{text}");
        assert!(text.contains("\"idle_timeout\": \"1h\""), "{text}");
        assert_eq!(get(&config, PRUNE).unwrap().as_deref(), Some("7d"));
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &fs::metadata(home.config_file()).unwrap().permissions(),
        );
        assert_eq!(mode & 0o777, 0o600);
        for key in KEYS {
            unset(&home, key).unwrap();
        }
        assert_eq!(load(&home).unwrap(), Config::default());
        assert_eq!(fs::read_to_string(home.config_file()).unwrap(), "{}\n");
    }

    #[test]
    fn unknown_keys_are_refused_and_unknown_tables_skipped() {
        let (_tmp, home) = home("config-unknown");
        let err = normalise("sandbox.defaults.gpus", "1", 8, 8192).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::NotSupported);
        home.ensure().unwrap();
        fs::write(
            home.config_file(),
            r#"{"future": {"x": 1}, "sandbox": {"defaults": {"cpus": 2, "gpus": 1}}}"#,
        )
        .unwrap();
        let err = load(&home).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::InvalidArgument);
        assert!(
            format!("{err:#}").contains("sandbox.defaults.gpus"),
            "{err:#}"
        );
        // The way out works on the file as it is.
        unset(&home, "sandbox.defaults.gpus").unwrap();
        assert_eq!(load(&home).unwrap().cpus, Some(2));
        assert!(
            fs::read_to_string(home.config_file())
                .unwrap()
                .contains("future")
        );
        // A key nobody set and nobody knows is said to be missing.
        let err = unset(&home, "nothing.here").unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::NotFound);
    }

    #[test]
    fn values_are_checked_against_the_machine() {
        assert!(normalise(CPUS, "16", 8, 8192).is_err());
        assert!(normalise(CPUS, "0", 8, 8192).is_err());
        assert!(normalise(MEMORY, "16GiB", 8, 8192).is_err());
        assert!(normalise(MEMORY, "64", 8, 8192).is_err());
        assert!(normalise(IDLE_TIMEOUT, "soon", 8, 8192).is_err());
        assert!(normalise(PRUNE, "2w", 8, 8192).is_err());
        assert!(normalise(OPEN, "yes", 8, 8192).is_err());
        assert_eq!(normalise(OPEN, "false", 8, 8192).unwrap(), json!(false));
        assert_eq!(normalise(IDLE_TIMEOUT, "0", 8, 8192).unwrap(), json!("0"));
        assert_eq!(normalise(PRUNE, "0", 8, 8192).unwrap(), json!("0d"));
    }

    #[test]
    fn a_bad_value_in_the_file_names_its_key() {
        let (_tmp, home) = home("config-bad");
        home.ensure().unwrap();
        fs::write(home.config_file(), r#"{"prune": {"older_than": "soon"}}"#).unwrap();
        let err = format!("{:#}", load(&home).unwrap_err());
        assert!(err.contains("prune.older_than"), "{err}");
        fs::write(home.config_file(), "not json").unwrap();
        assert!(format!("{:#}", load(&home).unwrap_err()).contains("not valid JSON"));
    }
}
