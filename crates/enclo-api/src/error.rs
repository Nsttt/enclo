//! Errors that carry a code a program can act on.
//!
//! Most of the crate returns `anyhow::Error` with a sentence for a person.
//! Where a caller has to decide something from the error, such as whether
//! to try again, the error carries a [`Code`] as well. It is attached with
//! [`coded`] where the error is made, travels inside the `anyhow` chain
//! under any context added later, and is read back with [`code_of`].
//!
//! A message stays what a person reads: printing a [`Coded`] prints its
//! message alone, so attaching a code changes nothing on the terminal.

use std::fmt;

pub use enclo_ctl::Code;

/// An error with its code. `retry` says the same request may work if sent
/// again in a moment, as the supervisor says of a sandbox that is stopping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coded {
    pub code: Code,
    pub message: String,
    pub retry: bool,
}

impl fmt::Display for Coded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Coded {}

/// An error with a code and a message.
pub fn coded(code: Code, message: impl Into<String>) -> anyhow::Error {
    Coded {
        code,
        message: message.into(),
        retry: false,
    }
    .into()
}

/// The same, for an error that is worth trying again in a moment.
pub fn coded_retry(code: Code, message: impl Into<String>) -> anyhow::Error {
    Coded {
        code,
        message: message.into(),
        retry: true,
    }
    .into()
}

/// The code of an error: the first one found along its chain, and
/// `internal` when nothing on the way says otherwise.
pub fn code_of(err: &anyhow::Error) -> Code {
    coded_of(err).map_or(Code::Internal, |coded| coded.code)
}

/// Whether an error says the request may work if it is sent again.
pub fn is_retry(err: &anyhow::Error) -> bool {
    coded_of(err).is_some_and(|coded| coded.retry)
}

fn coded_of(err: &anyhow::Error) -> Option<&Coded> {
    err.chain().find_map(|cause| cause.downcast_ref::<Coded>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn a_code_survives_the_context_added_on_its_way_up() {
        let err = coded(Code::Conflict, "sandbox sb_x is stopping");
        assert_eq!(format!("{err}"), "sandbox sb_x is stopping");
        let err = Err::<(), _>(err).context("starting exec 3").unwrap_err();
        assert_eq!(code_of(&err), Code::Conflict);
        assert!(!is_retry(&err));
        assert_eq!(
            format!("{err:#}"),
            "starting exec 3: sandbox sb_x is stopping"
        );

        let err = coded_retry(Code::Conflict, "stopping");
        assert!(is_retry(&err) && code_of(&err) == Code::Conflict);
    }

    #[test]
    fn an_error_nobody_coded_is_internal() {
        let err = anyhow::anyhow!("something broke");
        assert_eq!(code_of(&err), Code::Internal);
        assert!(!is_retry(&err));
    }
}
