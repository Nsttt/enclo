//! Which network policy a sandbox gets: `none`, `public` or `open`.
//!
//! The policies themselves, and what the shim enforces under each, are
//! `enclo_net::Policy`. This module is where the daemon decides: [`admit`]
//! takes what a create request names, or what a copy inherits, and refuses
//! `open` unless `network.open` in the config enables it, and always for a
//! sandbox the MCP server makes. Each policy is also a row in `state.db`,
//! which [`id_of`] and [`default_action_of`] describe.
//!
//! What it leaves out: rule lists, named policies and per-project policies,
//! which arrive in milestones 3 and 4.

use anyhow::Result;
pub use enclo_net::{Policy, Requester};

use crate::error::{Code, coded};

/// Every policy there is, in the order `GET /v1/node` lists them.
pub const ALL: [Policy; 3] = [Policy::Public, Policy::None, Policy::Open];

/// The policy's row in `state.db`.
pub fn id_of(policy: Policy) -> &'static str {
    match policy {
        Policy::None => "pol_none",
        Policy::Public => "pol_public",
        Policy::Open => "pol_open",
    }
}

/// What a connection the policy has no rule for gets, for its row.
pub fn default_action_of(policy: Policy) -> &'static str {
    match policy {
        Policy::None => "deny",
        Policy::Public | Policy::Open => "allow",
    }
}

/// The policies a create request can name on this host: `open` only when
/// the config enables it.
pub fn available(open_enabled: bool) -> Vec<Policy> {
    ALL.into_iter()
        .filter(|&p| p != Policy::Open || open_enabled)
        .collect()
}

/// The policy a name stands for. An unknown name is `not_supported`: a
/// sandbox that started with another network than its caller named is
/// worse than no sandbox.
pub fn parse(name: &str) -> Result<Policy> {
    name.parse::<Policy>()
        .map_err(|e| coded(Code::NotSupported, e.to_string()))
}

/// The policy a new sandbox gets: `wanted`, which is what the request
/// named or else what the sandbox it copies has, or `public`. `open` is
/// refused with `policy_denied` unless the config enables it, and always
/// when `requester` is the MCP server.
pub fn admit(wanted: Option<Policy>, open_enabled: bool, requester: Requester) -> Result<Policy> {
    Policy::admit(wanted, open_enabled, requester)
        .map_err(|refusal| coded(Code::PolicyDenied, refusal.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::code_of;

    #[test]
    fn public_is_the_default_and_unknown_names_are_not_supported() {
        assert_eq!(
            admit(None, false, Requester::Client).unwrap(),
            Policy::Public
        );
        assert_eq!(parse("none").unwrap(), Policy::None);
        assert_eq!(code_of(&parse("lan").unwrap_err()), Code::NotSupported);
    }

    #[test]
    fn open_needs_the_config_and_is_never_the_mcp_servers() {
        let open = Some(Policy::Open);
        assert_eq!(
            code_of(&admit(open, false, Requester::Client).unwrap_err()),
            Code::PolicyDenied
        );
        assert_eq!(admit(open, true, Requester::Client).unwrap(), Policy::Open);
        assert_eq!(
            code_of(&admit(open, true, Requester::Mcp).unwrap_err()),
            Code::PolicyDenied
        );
        assert_eq!(available(false), [Policy::Public, Policy::None]);
        assert_eq!(available(true).len(), 3);
    }
}
