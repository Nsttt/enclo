//! Which network policy a create request's `network.policy` names.
//!
//! This is the seam the network policies plug into. Today a sandbox has the
//! milestone 0 `public` mode, which reaches the public internet and nothing
//! on the host or on private ranges, or no network device at all, which is
//! `none`. [`resolve`] accepts those two, and every other name is
//! `not_supported`: a sandbox that started with a wider or narrower network
//! than its caller named is worse than no sandbox.
//!
//! What it leaves out: `open`, the floor's host entry, rule lists and the
//! DNS gateway, which the network track adds behind the same function.

use anyhow::Result;

use crate::error::{Code, coded};

/// A policy a sandbox can have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Its row in `state.db`.
    pub id: &'static str,
    pub name: &'static str,
    /// What the default action is, for its row.
    pub default_action: &'static str,
    /// Whether the guest gets a network device.
    pub network: bool,
}

pub const PUBLIC: Policy = Policy {
    id: "pol_public",
    name: "public",
    default_action: "allow",
    network: true,
};

pub const NONE: Policy = Policy {
    id: "pol_none",
    name: "none",
    default_action: "deny",
    network: false,
};

/// Every policy there is.
pub const ALL: [Policy; 2] = [PUBLIC, NONE];

/// The policy `requested` names, `None` being the default.
pub fn resolve(requested: Option<&str>) -> Result<Policy> {
    match requested {
        None => Ok(PUBLIC),
        Some(name) => ALL.into_iter().find(|p| p.name == name).ok_or_else(|| {
            coded(
                Code::NotSupported,
                format!(
                    "this daemon has the network policies \"public\" and \"none\", and not \
                     {name:?}"
                ),
            )
        }),
    }
}

/// The policy of a sandbox made with or without a network device.
pub fn of_network(network: bool) -> Policy {
    if network { PUBLIC } else { NONE }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::code_of;

    #[test]
    fn public_is_the_default_and_unknown_policies_are_not_supported() {
        assert_eq!(resolve(None).unwrap(), PUBLIC);
        assert!(!resolve(Some("none")).unwrap().network);
        assert_eq!(
            code_of(&resolve(Some("open")).unwrap_err()),
            Code::NotSupported
        );
    }
}
