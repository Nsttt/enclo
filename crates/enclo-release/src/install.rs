//! A release tree, and its copy in `~/.enclo/dist/<version>/`.
//!
//! A release unpacks to this tree, wherever it lands: Homebrew's own
//! directory for the package, or any directory of the user's.
//!
//! ```text
//! <root>/
//!   bin/enclo
//!   libexec/enclo-shim                 signed with the hypervisor entitlement
//!   libexec/mkfs.erofs
//!   lib/libkrun.2.dylib                the project's own builds, found by the
//!   lib/libkrunfw.6.dylib              shim at @loader_path/../lib
//!   share/enclo/system.erofs
//!   share/enclo/rootfs.json            the pin of the root image sandboxes
//!                                      boot, which is downloaded on first use
//!   share/enclo/sandbox-template.ext4.sparse
//!   share/enclo/files.sha256           every file above, and the ones below
//!   share/enclo/files.sha256.sig
//!   share/licenses/...
//!   LICENSE  VERSION
//! ```
//!
//! Sandboxes do not run from it. On first use, [`Release::install`] copies
//! the files under `libexec`, `lib` and `share/enclo` to
//! `~/.enclo/dist/<version>/` with the same layout, unpacks the template,
//! and checks every copy against the signed manifest. A later `brew
//! upgrade` replaces the tree and cannot touch the copy a running sandbox
//! uses. D29 in the decision log has the reasons.
//!
//! The copy is made in a temporary directory beside its final name and
//! renamed into place, so a directory under that name is always complete.
//! Two clients that race both copy, one rename wins, and the other uses the
//! winner's. A directory of that version that holds another build, which
//! only happens to someone who installs two builds of one version, is left
//! alone, and the copy goes to `<version>+<12 hex digits of the manifest's
//! hash>` instead. Nothing here ever deletes a copy: one that a stopped
//! sandbox still names has to stay.
//!
//! On APFS a copy within one volume is a clone, and takes no space until
//! one side changes.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use ed25519_compact::PublicKey;
use sha2::{Digest, Sha256};

use crate::keys;
use crate::manifest::{Manifest, to_hex};
use crate::sparse;

/// The manifest of a release tree, and its signature, relative to the root.
pub const MANIFEST: &str = "share/enclo/files.sha256";
pub const SIGNATURE: &str = "share/enclo/files.sha256.sig";
/// Names the version, as `enclo <version>` on its first line.
pub const VERSION_FILE: &str = "VERSION";
/// What a packed sparse file's name ends with. The copy drops it.
pub const SPARSE_SUFFIX: &str = ".sparse";
/// In a copy: the manifest it was made from, written last.
const STAMP: &str = ".manifest";

/// The directories of a release that sandboxes run from.
const RUNTIME: [&str; 3] = ["libexec/", "lib/", "share/enclo/"];

/// A release tree on disk.
#[derive(Clone, Debug)]
pub struct Release {
    root: PathBuf,
}

impl Release {
    /// The release that a binary at `<root>/bin/<name>` came in, if `root`
    /// has a release manifest. `exe` has to be the real path, with
    /// symlinks resolved: Homebrew's `bin/enclo` is a link into the tree.
    ///
    /// Nothing about the directory is trusted. What [`Release::install`]
    /// copies out of it is checked against a manifest signed by the release
    /// key.
    pub fn of_binary(exe: &Path) -> Option<Release> {
        let bin = exe.parent()?;
        if bin.file_name()? != "bin" {
            return None;
        }
        let root = bin.parent()?;
        root.join(MANIFEST)
            .is_file()
            .then(|| Release::at(root.to_path_buf()))
    }

    pub fn at(root: PathBuf) -> Release {
        Release { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Reads the tree's manifest and checks its signature against the
    /// keys this build trusts.
    pub fn manifest(&self) -> Result<(Manifest, Vec<u8>)> {
        self.manifest_with(&keys::trusted()?)
    }

    fn manifest_with(&self, trusted: &[PublicKey]) -> Result<(Manifest, Vec<u8>)> {
        let text = fs::read(self.root.join(MANIFEST))
            .with_context(|| format!("reading {}", self.root.join(MANIFEST).display()))?;
        let signature = fs::read_to_string(self.root.join(SIGNATURE))
            .with_context(|| format!("reading {}", self.root.join(SIGNATURE).display()))?;
        let manifest = Manifest::verify_with(&text, &signature, trusted)
            .with_context(|| format!("checking the release at {}", self.root.display()))?;
        Ok((manifest, text))
    }

    /// Makes sure `dist/<version>/` holds this release's runtime, copying
    /// it there if it does not, and returns that directory. `version` is
    /// the calling binary's own, and the release has to be of it.
    pub fn install(&self, dist: &Path, version: &str) -> Result<PathBuf> {
        self.install_with(dist, version, &keys::trusted()?)
    }

    fn install_with(&self, dist: &Path, version: &str, trusted: &[PublicKey]) -> Result<PathBuf> {
        let (manifest, text) = self.manifest_with(trusted)?;
        let version_file = self.root.join(VERSION_FILE);
        let stated = fs::read(&version_file)
            .with_context(|| format!("reading {}", version_file.display()))?;
        manifest.check_bytes(VERSION_FILE, &stated)?;
        let stated = String::from_utf8_lossy(&stated);
        let first = stated.lines().next().unwrap_or_default();
        if first != format!("enclo {version}") {
            bail!(
                "the release at {} says {first:?}, and this enclo is {version}",
                self.root.display()
            );
        }

        let short = to_hex(&Sha256::digest(&text)[..6]);
        let candidates = [dist.join(version), dist.join(format!("{version}+{short}"))];
        for candidate in &candidates {
            match fs::read(candidate.join(STAMP)) {
                Ok(stamp) if stamp == text => return Ok(candidate.clone()),
                // Another build of the same version, or something that is not
                // a copy at all. Neither is touched.
                Ok(_) => continue,
                Err(err) if err.kind() == io::ErrorKind::NotFound && !candidate.exists() => {
                    return self.copy(&manifest, &text, dist, candidate);
                }
                Err(_) => continue,
            }
        }
        bail!(
            "{} and {} both hold something other than this release. Move one of them away",
            candidates[0].display(),
            candidates[1].display()
        )
    }

    /// Copies the runtime into a temporary directory and renames it to
    /// `target`.
    fn copy(
        &self,
        manifest: &Manifest,
        text: &[u8],
        dist: &Path,
        target: &Path,
    ) -> Result<PathBuf> {
        fs::create_dir_all(dist).with_context(|| format!("creating {}", dist.display()))?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let temp = dist.join(format!(".{name}.{}.{nanos}.tmp", std::process::id()));
        fs::create_dir(&temp).with_context(|| format!("creating {}", temp.display()))?;
        let result = self.fill(manifest, text, &temp);
        if let Err(err) = result {
            let _ = fs::remove_dir_all(&temp);
            return Err(err);
        }
        match fs::rename(&temp, target) {
            Ok(()) => Ok(target.to_path_buf()),
            Err(err) => {
                let _ = fs::remove_dir_all(&temp);
                // Another process got there first with the same release.
                if fs::read(target.join(STAMP)).is_ok_and(|stamp| stamp == text) {
                    return Ok(target.to_path_buf());
                }
                Err(err).with_context(|| format!("moving the copy to {}", target.display()))
            }
        }
    }

    fn fill(&self, manifest: &Manifest, text: &[u8], into: &Path) -> Result<()> {
        let mut copied = 0;
        for name in manifest.names() {
            if !RUNTIME.iter().any(|dir| name.starts_with(dir)) || name == MANIFEST {
                continue;
            }
            let src = self.root.join(name);
            if let Some(unpacked) = name.strip_suffix(SPARSE_SUFFIX) {
                // Read once, so what is checked is what is unpacked.
                let packed =
                    fs::read(&src).with_context(|| format!("reading {}", src.display()))?;
                manifest.check_bytes(name, &packed)?;
                let dst = into.join(unpacked);
                make_parent(&dst)?;
                sparse::unpack(&packed, &dst)?;
            } else {
                let dst = into.join(name);
                make_parent(&dst)?;
                fs::copy(&src, &dst)
                    .with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
                // The copy is what runs, so the copy is what is checked.
                manifest.check(name, &dst)?;
            }
            copied += 1;
        }
        if copied == 0 {
            bail!("the release's manifest lists nothing to run sandboxes from");
        }
        fs::write(into.join(STAMP), text).context("writing the copy's manifest")?;
        Ok(())
    }
}

fn make_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{public_key, sha256_file, sign};

    // The tests sign with a key of their own and trust it through
    // `install_with`. `install` is the same with the keys of the build.

    const SEED: [u8; 32] = [3; 32];

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("enclo-install-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A release tree with a manifest signed by `SEED`.
    fn tree(root: &Path, version: &str) -> (Manifest, Vec<u8>) {
        let files: &[(&str, &[u8])] = &[
            ("bin/enclo", b"cli"),
            ("libexec/enclo-shim", b"shim"),
            ("lib/libkrun.2.dylib", b"vmm"),
            ("share/enclo/system.erofs", b"system"),
            ("LICENSE", b"MIT"),
        ];
        for (name, bytes) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        fs::write(
            root.join(VERSION_FILE),
            format!("enclo {version}\ncommit abc\n"),
        )
        .unwrap();
        let disk = root.join("disk");
        fs::write(&disk, b"ext4").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&disk)
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        let packed = root.join("share/enclo/sandbox-template.ext4.sparse");
        sparse::pack(&disk, &packed).unwrap();
        fs::remove_file(&disk).unwrap();

        sign_tree(root)
    }

    /// Writes and signs the manifest of the files `tree` makes.
    fn sign_tree(root: &Path) -> (Manifest, Vec<u8>) {
        let mut entries = Vec::new();
        for name in [
            "bin/enclo",
            "libexec/enclo-shim",
            "lib/libkrun.2.dylib",
            "share/enclo/system.erofs",
            "share/enclo/sandbox-template.ext4.sparse",
            "LICENSE",
            VERSION_FILE,
        ] {
            entries.push((name.to_owned(), sha256_file(&root.join(name)).unwrap()));
        }
        let text = Manifest::from_entries(entries)
            .unwrap()
            .to_text()
            .into_bytes();
        fs::write(root.join(MANIFEST), &text).unwrap();
        fs::write(root.join(SIGNATURE), sign(&text, &SEED)).unwrap();
        let checked = Manifest::verify_with(
            &text,
            &fs::read_to_string(root.join(SIGNATURE)).unwrap(),
            &[public_key(&SEED)],
        )
        .unwrap();
        (checked, text)
    }

    #[test]
    fn a_binary_in_a_tree_with_a_manifest_belongs_to_it() {
        let dir = temp("of-binary");
        tree(&dir, "0.3.0");
        let release = Release::of_binary(&dir.join("bin/enclo")).unwrap();
        assert_eq!(release.root(), dir);
        assert!(Release::of_binary(&dir.join("libexec/enclo-shim")).is_none());
        assert!(Release::of_binary(Path::new("/usr/bin/true")).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_copy_holds_the_runtime_with_the_template_unpacked() {
        let dir = temp("copy");
        let root = dir.join("release");
        let (manifest, text) = tree(&root, "0.3.0");
        let dist = dir.join("dist");
        let release = Release::at(root.clone());
        let copy = release
            .copy(&manifest, &text, &dist, &dist.join("0.3.0"))
            .unwrap();
        assert_eq!(copy, dist.join("0.3.0"));
        assert_eq!(fs::read(copy.join("libexec/enclo-shim")).unwrap(), b"shim");
        assert_eq!(fs::read(copy.join("lib/libkrun.2.dylib")).unwrap(), b"vmm");
        assert_eq!(
            fs::read(copy.join("share/enclo/system.erofs")).unwrap(),
            b"system"
        );
        let template = copy.join("share/enclo/sandbox-template.ext4");
        assert_eq!(fs::metadata(&template).unwrap().len(), 1 << 30);
        assert!(
            !copy
                .join("share/enclo/sandbox-template.ext4.sparse")
                .exists()
        );
        assert!(
            !copy.join("bin").exists(),
            "the CLI is not part of the runtime"
        );
        assert!(!copy.join("LICENSE").exists());
        assert_eq!(fs::read(copy.join(STAMP)).unwrap(), text);
        // Nothing temporary is left beside it.
        let names: Vec<_> = fs::read_dir(&dist)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["0.3.0"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_changed_after_signing_stops_the_copy_and_leaves_nothing() {
        let dir = temp("tampered");
        let root = dir.join("release");
        let (manifest, text) = tree(&root, "0.3.0");
        fs::write(root.join("libexec/enclo-shim"), b"evil").unwrap();
        let dist = dir.join("dist");
        let err = Release::at(root)
            .copy(&manifest, &text, &dist, &dist.join("0.3.0"))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("libexec/enclo-shim has sha256"),
            "{err:#}"
        );
        assert_eq!(fs::read_dir(&dist).unwrap().count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_copies_once_and_then_reuses_the_copy() {
        let dir = temp("install");
        let root = dir.join("release");
        tree(&root, "0.3.0");
        let dist = dir.join("dist");
        let trusted = [public_key(&SEED)];
        let release = Release::at(root.clone());
        let first = release.install_with(&dist, "0.3.0", &trusted).unwrap();
        assert_eq!(first, dist.join("0.3.0"));
        // A second call finds it, and does not copy again.
        fs::write(first.join("lib/marker"), "kept").unwrap();
        let second = release.install_with(&dist, "0.3.0", &trusted).unwrap();
        assert_eq!(second, first);
        assert!(first.join("lib/marker").exists());

        // Another build of the same version goes beside it, and the first
        // copy is left as it was.
        fs::write(root.join(VERSION_FILE), "enclo 0.3.0\ncommit def\n").unwrap();
        sign_tree(&root);
        let rebuilt = Release::at(root.clone());
        let other = rebuilt.install_with(&dist, "0.3.0", &trusted).unwrap();
        let name = other.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("0.3.0+") && name.len() == "0.3.0+".len() + 12,
            "{name}"
        );
        assert!(first.join("lib/marker").exists());

        // A release of another version is refused by this binary.
        let err = rebuilt.install_with(&dist, "0.4.0", &trusted).unwrap_err();
        assert!(
            format!("{err:#}").contains("this enclo is 0.4.0"),
            "{err:#}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_tree_signed_by_an_untrusted_key_is_not_installed() {
        // `tree` signs with a key no build trusts.
        let dir = temp("untrusted");
        let root = dir.join("release");
        tree(&root, "0.3.0");
        let err = Release::at(root)
            .install(&dir.join("dist"), "0.3.0")
            .unwrap_err();
        assert!(format!("{err:#}").contains("does not trust"), "{err:#}");
        assert!(!dir.join("dist").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
