//! Which root image a sandbox boots, and the images the daemon has built.
//!
//! A create request's `image` is a reference such as `python:3.12`. The
//! daemon pulls it from its registry and builds its root image with
//! `enclo_image`, once per manifest digest, into the data directory, and
//! the sandbox boots from that. Leaving it out, or naming `wolfi` or
//! `default`, means the Wolfi root image that comes with the release,
//! which needs no registry. `alpine` is no longer a name for it: it is a
//! reference like any other, to Docker Hub's `alpine`. A copy of a sandbox
//! keeps the image of the one it copies, since its disk is an overlay on
//! that image.
//!
//! Each built image is a row in `state.db` too, named `img_` and twelve
//! hex digits of its digest, so a sandbox's row says what it runs.
//!
//! A release does not carry its Wolfi root: it pins it, and `rootfs.rs`
//! downloads it the first time a sandbox needs it. Pulling `default` or
//! `wolfi` waits for that download.
//!
//! What it leaves out: a pinned `mkfs.erofs` in the release. Until there is
//! one, a pull needs erofs-utils installed: Homebrew's on a Mac, the
//! distribution's on Linux. And private registries.

use std::path::{Path, PathBuf};

use anyhow::Result;
use enclo_api::types::ImageInfo;

use crate::error::{Code, coded};
use crate::home::{Dist, Home};
use crate::service::Daemon;
use crate::store::{self, ImageChoice, Meta};

/// The image row of the dist's Wolfi root, in `state.db`.
pub const BUNDLED_ID: &str = "img_bundled";
/// Its name, as the API reports it.
pub const BUNDLED_NAME: &str = "wolfi";
/// The names that mean it.
const BUNDLED_NAMES: [&str; 2] = ["wolfi", "default"];

/// Whether `name` means the image that comes with enclo.
pub fn is_bundled(name: &str) -> bool {
    BUNDLED_NAMES.contains(&name) || name == BUNDLED_ID
}

/// Downloads the image that comes with enclo, when its release pins it and
/// it is not here yet, waiting as long as that takes. Its row as `list`
/// shows it.
pub fn pull_bundled(d: &Daemon) -> Result<ImageInfo> {
    let dist = Dist::find(&d.home)?;
    crate::rootfs::ensure(&dist, Some(crate::rootfs::PULL_WAIT))?;
    Ok(bundled_info(&d.home))
}

/// What a create request's `image` names: the bundled root, or a built
/// image. `None` from [`resolve`] means it named nothing, so a copy keeps
/// its source's image and anything else gets the bundled one.
pub fn resolve(d: &Daemon, requested: Option<&str>) -> Result<Option<ImageChoice>> {
    match requested {
        None => Ok(None),
        Some(name) if BUNDLED_NAMES.contains(&name) => Ok(Some(ImageChoice {
            name: BUNDLED_NAME.to_owned(),
            root: PathBuf::new(),
            env: Vec::new(),
        })),
        Some(name) => {
            let image = pull(d, name)?;
            Ok(Some(ImageChoice {
                name: name.to_owned(),
                root: image.root,
                env: image.config.env,
            }))
        }
    }
}

/// Pulls `name` and builds its root image, unless it is built already,
/// and records its row.
pub fn pull(d: &Daemon, name: &str) -> Result<enclo_image::Image> {
    enclo_image::reference::Reference::parse(name)
        .map_err(|e| coded(Code::InvalidArgument, format!("{e:#}")))?;
    let store = store_of(&d.home)?;
    let image = store
        .pull(name, enclo_image::oci_arch(), &mut |line| {
            eprintln!("enclod: {line}")
        })
        .map_err(|e| coded(Code::ImageNotFound, format!("{e:#}")))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    d.db().ensure_image(
        &id_of_digest(&image.digest),
        &image.digest,
        &image.arch,
        image.references.first().map_or(name, String::as_str),
        now,
    )?;
    Ok(image)
}

/// The image a sandbox boots: its row's id and the name the API shows.
pub fn row_of(meta: &Meta) -> (String, String) {
    match (&meta.root_image, &meta.image) {
        (Some(root), Some(name)) => (
            digest_of_root(Path::new(root))
                .map_or_else(|| BUNDLED_ID.to_owned(), |d| id_of_digest(&d)),
            name.clone(),
        ),
        _ => (BUNDLED_ID.to_owned(), BUNDLED_NAME.to_owned()),
    }
}

/// Every image there is: the bundled one first, then those built here,
/// newest first.
pub fn list(d: &Daemon) -> Result<Vec<ImageInfo>> {
    let mut images = vec![bundled_info(&d.home)];
    let store = store_of(&d.home).ok();
    let built = match &store {
        Some(store) => store.list()?,
        None => enclo_image::Store::new(&data_dir(&d.home), Path::new("mkfs.erofs")).list()?,
    };
    let used = users(&d.home)?;
    images.extend(built.into_iter().map(|image| info_of(&image, &used)));
    Ok(images)
}

/// Removes a built image, by its id, its digest or a reference it was
/// pulled as. One a sandbox boots from is refused.
pub fn remove(d: &Daemon, text: &str) -> Result<ImageInfo> {
    if text == BUNDLED_ID || BUNDLED_NAMES.contains(&text) {
        return Err(coded(
            Code::InvalidArgument,
            "the bundled Wolfi image comes with enclo and cannot be removed",
        ));
    }
    let store = enclo_image::Store::new(&data_dir(&d.home), Path::new("mkfs.erofs"));
    let images = store.list()?;
    let found = images.iter().find(|image| {
        id_of_digest(&image.digest) == text
            || image.digest == text
            || image.references.iter().any(|r| r == text)
            || enclo_image::reference::Reference::parse(text)
                .is_ok_and(|r| image.references.contains(&r.short()))
    });
    let Some(image) = found else {
        return Err(coded(
            Code::NotFound,
            format!("no image here is {text:?}. `enclo image ls` lists them"),
        ));
    };
    let used = users(&d.home)?;
    if let Some(sandboxes) = used.get(&image.root) {
        return Err(coded(
            Code::Conflict,
            format!(
                "{} is the image of {}, so it stays until {} removed",
                image
                    .references
                    .first()
                    .map_or(image.digest.as_str(), String::as_str),
                sandboxes.join(", "),
                if sandboxes.len() == 1 {
                    "that sandbox is"
                } else {
                    "they are"
                }
            ),
        ));
    }
    let info = info_of(image, &used);
    store.remove(&image.digest)?;
    let _ = d.db().delete_image(&id_of_digest(&image.digest));
    Ok(info)
}

/// The names `GET /v1/node` lists: the bundled image and what is built.
pub fn names(d: &Daemon) -> Vec<String> {
    let mut names = vec![BUNDLED_NAME.to_owned()];
    if let Ok(built) = enclo_image::Store::new(&data_dir(&d.home), Path::new("mkfs.erofs")).list() {
        names.extend(
            built
                .into_iter()
                .filter_map(|i| i.references.into_iter().next()),
        );
    }
    names
}

/// Where the image cache lives: the daemon's data directory.
pub fn data_dir(home: &Home) -> PathBuf {
    home.root().join("data")
}

/// The `mkfs.erofs` a pull builds with: the release's own when it has
/// one, else the one on PATH, else Homebrew's.
pub fn mkfs_erofs(home: &Home) -> Result<PathBuf> {
    if let Ok(dist) = Dist::find(home) {
        if let Some(dir) = dist.shim.parent() {
            let bundled = dir.join("mkfs.erofs");
            if bundled.is_file() {
                return Ok(bundled);
            }
        }
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&path)
        .chain(["/opt/homebrew/bin", "/usr/local/bin", "/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|dir| dir.join("mkfs.erofs"))
        .find(|candidate| candidate.is_file());
    on_path.ok_or_else(|| {
        coded(
            Code::ImageNotFound,
            "building an image needs mkfs.erofs, from erofs-utils 1.7 or newer, and none was \
             found. Install it: `brew install erofs-utils` on a Mac, `apt install erofs-utils` on \
             Debian or Ubuntu",
        )
    })
}

fn store_of(home: &Home) -> Result<enclo_image::Store> {
    Ok(enclo_image::Store::new(&data_dir(home), &mkfs_erofs(home)?))
}

/// The row id of a built image.
fn id_of_digest(digest: &str) -> String {
    let hex = digest.trim_start_matches("sha256:");
    format!("img_{}", &hex[..12.min(hex.len())])
}

/// The digest a root image's file name holds: `sha256-<hex>.erofs`.
fn digest_of_root(root: &Path) -> Option<String> {
    let name = root.file_name()?.to_str()?;
    let hex = name.strip_prefix("sha256-")?.strip_suffix(".erofs")?;
    Some(format!("sha256:{hex}"))
}

/// Which sandboxes boot from each root image.
fn users(home: &Home) -> Result<std::collections::HashMap<PathBuf, Vec<String>>> {
    let mut used: std::collections::HashMap<PathBuf, Vec<String>> = Default::default();
    if !home.sandboxes().is_dir() {
        return Ok(used);
    }
    for info in store::list(home)? {
        if let Some(root) = &info.meta.root_image {
            used.entry(PathBuf::from(root))
                .or_default()
                .push(info.meta.name.clone().unwrap_or(info.meta.id.clone()));
        }
    }
    Ok(used)
}

fn info_of(
    image: &enclo_image::Image,
    used: &std::collections::HashMap<PathBuf, Vec<String>>,
) -> ImageInfo {
    ImageInfo {
        id: id_of_digest(&image.digest),
        digest: Some(image.digest.clone()),
        references: image.references.clone(),
        arch: image.arch.clone(),
        size_bytes: image.size,
        created_at: Some(crate::service::rfc3339(image.created as i64)),
        sandboxes: used.get(&image.root).map_or(0, Vec::len) as u64,
        bundled: false,
    }
}

fn bundled_info(home: &Home) -> ImageInfo {
    let size = Dist::find(home)
        .ok()
        .and_then(|dist| std::fs::metadata(&dist.root_image).ok())
        .map_or(0, |m| m.len());
    let used = store::list(home).map_or(0, |all| {
        all.iter().filter(|i| i.meta.root_image.is_none()).count() as u64
    });
    ImageInfo {
        id: BUNDLED_ID.to_owned(),
        digest: None,
        references: vec![BUNDLED_NAME.to_owned()],
        arch: enclo_image::oci_arch().to_owned(),
        size_bytes: size,
        created_at: None,
        sandboxes: used,
        bundled: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_root_image_names_its_digest_and_its_row() {
        let digest = format!("sha256:{}", "ab".repeat(32));
        let root = PathBuf::from(format!("/d/images/sha256-{}.erofs", "ab".repeat(32)));
        assert_eq!(digest_of_root(&root).as_deref(), Some(digest.as_str()));
        assert_eq!(id_of_digest(&digest), "img_abababababab");
        assert_eq!(digest_of_root(Path::new("/d/rootfs.erofs")), None);
    }
}
