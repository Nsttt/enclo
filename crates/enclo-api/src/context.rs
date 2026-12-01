//! Contexts: the places a client's sandboxes run. `local` is this
//! machine's daemon. Any other is a deployed host, reached over SSH.
//!
//! They are kept in `contexts.json` in the home, with the one that is
//! current:
//!
//! ```json
//! {
//!   "current": "box",
//!   "contexts": {
//!     "box": { "ssh": "deploy@203.0.113.7", "port": 22, "key": "/home/me/.enclo/keys/box" }
//!   }
//! }
//! ```
//!
//! Which one a command uses, first match wins: `--context`, which the CLI
//! turns into `ENCLO_CONTEXT`, then `ENCLO_CONTEXT`, then `current`, then
//! `local`. `enclo mcp` resolves it once, when it starts. A context that
//! cannot be reached is an error, and nothing falls back to another.
//!
//! What it leaves out: the TOML config the design documents describe,
//! which does not exist yet. 05-control-plane-api says where contexts go
//! then.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::error::{Code, coded};

/// The context of this machine's own daemon.
pub const LOCAL: &str = "local";
/// The variable that names the context, for one command or a session.
pub const VAR: &str = "ENCLO_CONTEXT";
const FILE: &str = "contexts.json";

/// A deployed host.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    /// What `ssh` is given: `user@host`, or a name from `~/.ssh/config`.
    pub ssh: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The key deploy made for it, which can only reach the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<PathBuf>,
    /// The command to run there instead of `enclo dial-stdio`, for a host
    /// where `enclo` is not on the login's PATH and no forced command is
    /// set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_command: Option<String>,
    /// The host's architecture as deploy found it, for messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contexts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default)]
    pub contexts: BTreeMap<String, Remote>,
}

/// The context a command uses: its name, and the host when it is not
/// `local`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub name: String,
    pub remote: Option<Remote>,
}

impl Contexts {
    pub fn load(home: &Path) -> Result<Contexts> {
        let path = home.join(FILE);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                coded(
                    Code::InvalidArgument,
                    format!("{} is not valid: {e}", path.display()),
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Contexts::default()),
            Err(e) => Err(anyhow::Error::from(e).context(format!("reading {}", path.display()))),
        }
    }

    pub fn save(&self, home: &Path) -> Result<()> {
        fs::create_dir_all(home).with_context(|| format!("creating {}", home.display()))?;
        let path = home.join(FILE);
        let tmp = home.join(format!(".{FILE}.{}", std::process::id()));
        let mut text = serde_json::to_string_pretty(self)?;
        text.push('\n');
        fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))
    }

    /// The context a command uses, by the order at the top of the file.
    pub fn resolve(&self, asked: Option<&str>) -> Result<Resolved> {
        let from_env = std::env::var(VAR).ok().filter(|v| !v.is_empty());
        let name = asked
            .map(str::to_owned)
            .or(from_env)
            .or_else(|| self.current.clone())
            .unwrap_or_else(|| LOCAL.to_owned());
        self.named(&name)
    }

    pub fn named(&self, name: &str) -> Result<Resolved> {
        if name == LOCAL {
            return Ok(Resolved {
                name: LOCAL.to_owned(),
                remote: None,
            });
        }
        match self.contexts.get(name) {
            Some(remote) => Ok(Resolved {
                name: name.to_owned(),
                remote: Some(remote.clone()),
            }),
            None => Err(coded(
                Code::NotFound,
                format!(
                    "there is no context called {name:?}. `enclo context` lists them, and \
                     `enclo deploy` or `enclo context add` makes one"
                ),
            )),
        }
    }

    pub fn add(&mut self, name: &str, remote: Remote) -> Result<()> {
        check_name(name)?;
        self.contexts.insert(name.to_owned(), remote);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Result<Remote> {
        let removed = self.contexts.remove(name).ok_or_else(|| {
            coded(
                Code::NotFound,
                format!("there is no context called {name:?}"),
            )
        })?;
        if self.current.as_deref() == Some(name) {
            self.current = None;
        }
        Ok(removed)
    }

    /// Makes `name` current. `local` is the same as none.
    pub fn use_context(&mut self, name: &str) -> Result<()> {
        self.named(name)?;
        self.current = (name != LOCAL).then(|| name.to_owned());
        Ok(())
    }
}

/// A context's name: letters, digits, `-`, `_` and `.`, and not `local`.
pub fn check_name(name: &str) -> Result<()> {
    if name == LOCAL {
        bail!("`local` is this machine's own context, and cannot name a host");
    }
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !ok {
        return Err(coded(
            Code::InvalidArgument,
            format!("{name:?} is not a context name: letters, digits, - _ and ., at most 64"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_is_the_default_and_a_remote_is_found_by_name() {
        let mut contexts = Contexts::default();
        // SAFETY of the variable: this test does not set it, and none sets
        // it for the test binary.
        if std::env::var_os(VAR).is_some() {
            return;
        }
        assert_eq!(contexts.resolve(None).unwrap().name, LOCAL);
        contexts
            .add(
                "box",
                Remote {
                    ssh: "deploy@host".into(),
                    ..Remote::default()
                },
            )
            .unwrap();
        contexts.use_context("box").unwrap();
        let resolved = contexts.resolve(None).unwrap();
        assert_eq!(resolved.remote.unwrap().ssh, "deploy@host");
        assert_eq!(contexts.resolve(Some("local")).unwrap().remote, None);
        assert!(contexts.resolve(Some("nope")).is_err());
        assert!(check_name("local").is_err() && check_name("a b").is_err());
        contexts.remove("box").unwrap();
        assert_eq!(contexts.current, None);
    }
}
