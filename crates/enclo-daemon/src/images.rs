//! Which root image a create request's `image` names.
//!
//! This is the seam the image builder plugs into. Today there is one root
//! image, the Alpine root of the installed dist, and [`resolve`] accepts
//! only a request that names it or names none. Every other name is
//! `not_supported`: the daemon cannot honour it, and must not boot Alpine
//! in its place.
//!
//! What it leaves out: OCI pulls, the cache, and `enclo image ls` and
//! `rm`, which the images track adds behind the same function.

use anyhow::Result;

use crate::error::{Code, coded};

/// The image row of the dist's Alpine root, in `state.db`.
pub const BUNDLED_ID: &str = "img_bundled";
/// Its name, as the API reports it.
pub const BUNDLED_NAME: &str = "alpine";
/// The names that mean it.
const BUNDLED_NAMES: [&str; 2] = ["alpine", "default"];

/// An image a sandbox can boot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    /// Its row in `state.db`.
    pub id: &'static str,
    /// What the API says the sandbox runs.
    pub name: &'static str,
}

/// The image `requested` names, `None` being the default.
pub fn resolve(requested: Option<&str>) -> Result<Image> {
    match requested {
        None => Ok(bundled()),
        Some(name) if BUNDLED_NAMES.contains(&name) => Ok(bundled()),
        Some(name) => Err(coded(
            Code::NotSupported,
            format!(
                "this daemon boots only its bundled Alpine root image, and cannot run {name:?}. \
                 Leave `image` out, or name \"alpine\""
            ),
        )),
    }
}

/// The images there are, for `GET /v1/node`.
pub fn names() -> Vec<String> {
    vec![BUNDLED_NAME.to_owned()]
}

fn bundled() -> Image {
    Image {
        id: BUNDLED_ID,
        name: BUNDLED_NAME,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::code_of;

    #[test]
    fn the_bundled_image_is_the_default_and_nothing_else_is_there() {
        assert_eq!(resolve(None).unwrap().name, "alpine");
        assert_eq!(resolve(Some("alpine")).unwrap().id, BUNDLED_ID);
        let err = resolve(Some("python:3.12")).unwrap_err();
        assert_eq!(code_of(&err), Code::NotSupported);
    }
}
