//! Where things are on disk: `ENCLO_HOME`, the sandboxes in it, and the
//! installed shim and guest images, which together are called the dist.
//!
//! ```text
//! $ENCLO_HOME/
//!   dist/current -> dist/dev        what `make install` writes
//!   bin/enclo
//!   current                         id of the last sandbox created
//!   sandboxes/<id>/
//!     meta.json  disk.ext4  lock
//!     used                          its mtime is when it was last used
//!     run/                          the supervisor's run directory:
//!       spec.json  shim.log  ctl.sock  vm.json  last.json  console.log
//!     execs/<n>/                    one directory per exec:
//!       request.json  stdout  stderr  result.json
//! ```
//!
//! A packaged install, such as the Homebrew cask of D33, keeps the dist
//! outside the home, beside the binary: `<prefix>/bin/enclo` with
//! `<prefix>/libexec/enclo/`.
//!
//! A release tree (D29) is not run from where it was unpacked. On first use
//! its runtime is checked against its signed manifest and copied to
//! `$ENCLO_HOME/dist/<version>/`, and sandboxes run from that copy. See
//! `enclo_release::install`.
//!
//! This file only builds paths and finds the dist. It creates nothing except
//! the home directory itself, and it never takes an id from a string: every
//! path under `sandboxes` is built from a [`SandboxId`], which has already
//! been checked.

use std::env;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use enclo_sys::fs::DirBuilderExt;

use crate::error::{Code, coded};
use crate::id::SandboxId;

/// The files of a dist, by the names `make install` and a release give them.
#[cfg(unix)]
pub const SHIM: &str = "enclo-shim";
#[cfg(windows)]
pub const SHIM: &str = "enclo-shim.exe";
pub const SYSTEM_IMAGE: &str = "system.erofs";
pub const ROOT_IMAGE: &str = "rootfs.erofs";
/// What a release carries in place of the root image: where to download
/// it, and its checksum. See `enclo_image::remote`.
pub const ROOT_PIN: &str = "rootfs.json";
pub const TEMPLATE: &str = "sandbox-template.ext4";

/// The root of everything enclo keeps: `ENCLO_HOME`, or `~/.enclo`.
#[derive(Clone, Debug)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    /// Reads `ENCLO_HOME`, falling back to `.enclo` in the home directory.
    pub fn from_env() -> Result<Home> {
        let root = match env::var_os("ENCLO_HOME").filter(|v| !v.is_empty()) {
            Some(root) => PathBuf::from(root),
            None => {
                let home = env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| {
                        anyhow!("neither ENCLO_HOME nor HOME is set, set ENCLO_HOME to a directory")
                    })?;
                PathBuf::from(home).join(".enclo")
            }
        };
        // The supervisor changes directory, so every path handed to it has
        // to be absolute.
        let root = if root.is_absolute() {
            root
        } else {
            env::current_dir()
                .context("finding the working directory")?
                .join(root)
        };
        Ok(Home { root })
    }

    /// A home at a given directory. Tests use this, so they never read the
    /// environment and never see the real `~/.enclo`.
    pub fn at(root: impl Into<PathBuf>) -> Home {
        Home { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn sandboxes(&self) -> PathBuf {
        self.root.join("sandboxes")
    }

    /// The file that holds the id `current` stands for.
    pub fn current_file(&self) -> PathBuf {
        self.root.join("current")
    }

    /// Where enclo's own root image goes when a release downloads it.
    pub fn root_images(&self) -> PathBuf {
        self.root.join("data").join("rootfs")
    }

    /// The settings `enclo config` writes. See `config.rs`.
    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.json")
    }

    /// Held while a name is looked up and taken, so two sandboxes never get
    /// one name. Beside `sandboxes`, not in it, where only sandboxes are.
    pub fn names_lock(&self) -> PathBuf {
        self.root.join("names.lock")
    }

    pub fn sandbox(&self, id: &SandboxId) -> SandboxPaths {
        SandboxPaths {
            dir: self.sandboxes().join(id.as_str()),
        }
    }

    /// Creates the home and its `sandboxes` directory, readable by the owner
    /// only: command output and disks can hold secrets.
    pub fn ensure(&self) -> Result<()> {
        let sandboxes = self.sandboxes();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&sandboxes)
            .with_context(|| format!("creating {}", sandboxes.display()))?;
        self.check_private()
    }

    /// Refuses a home that someone else could rearrange.
    ///
    /// A directory that was already there keeps the owner and the mode it
    /// had. Each sandbox is private whatever those are, so nobody else can
    /// read a disk or a command's output. But whoever can write to the home
    /// or to `sandboxes` can rename what is in them, and enclo later starts
    /// the program a sandbox's files name. So both must belong to this user
    /// and be writable by this user only. A directory that does not exist
    /// yet passes: there is nothing in it to rearrange.
    ///
    /// On Windows a directory has an ACL and no mode, and this check is not
    /// made: a home under the user's profile, which is where enclo puts it,
    /// inherits an ACL that lets in only the user, SYSTEM and the
    /// administrators. A home set elsewhere with ENCLO_HOME is the user's to
    /// keep private.
    #[cfg(windows)]
    pub fn check_private(&self) -> Result<()> {
        Ok(())
    }

    /// See the Windows version above for what this checks.
    #[cfg(unix)]
    pub fn check_private(&self) -> Result<()> {
        // SAFETY: geteuid takes no arguments and cannot fail.
        let me = unsafe { libc::geteuid() };
        for dir in [self.root.clone(), self.sandboxes()] {
            let meta = match fs::metadata(&dir) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("looking at {}", dir.display())),
            };
            if meta.uid() != me {
                bail!(
                    "{} belongs to another user, so enclo will not keep sandboxes in it. Set \
                     ENCLO_HOME to a directory of your own",
                    dir.display()
                );
            }
            let mode = meta.permissions().mode() & 0o7777;
            if mode & 0o022 != 0 {
                bail!(
                    "{} can be written to by other users, its mode is {mode:o}, so enclo will \
                     not keep sandboxes in it. Run `chmod 0700 {}`, or set ENCLO_HOME to a \
                     directory of enclo's own",
                    dir.display(),
                    dir.display()
                );
            }
        }
        Ok(())
    }
}

/// The paths inside one sandbox's directory.
#[derive(Clone, Debug)]
pub struct SandboxPaths {
    dir: PathBuf,
}

impl SandboxPaths {
    /// For a sandbox that is being assembled somewhere other than its final
    /// place.
    pub fn at(dir: impl Into<PathBuf>) -> SandboxPaths {
        SandboxPaths { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn meta(&self) -> PathBuf {
        self.dir.join("meta.json")
    }

    pub fn disk(&self) -> PathBuf {
        self.dir.join("disk.ext4")
    }

    pub fn lock(&self) -> PathBuf {
        self.dir.join("lock")
    }

    /// What enclo 0.1.0 kept while a command ran: the process id of the
    /// detached runner that held the lock. Nothing writes it any more. It is
    /// read only to recognise such a runner, and deleted where found.
    pub fn runner_pid(&self) -> PathBuf {
        self.dir.join("runner.pid")
    }

    /// An empty file whose modification time is when the sandbox was last
    /// used. The supervisor touches it.
    pub fn used(&self) -> PathBuf {
        self.dir.join("used")
    }

    /// The supervisor's run directory: its sockets, its state files, the
    /// console log.
    /// When the sandbox's time to live runs out, in Unix seconds, written
    /// by the daemon and read when its VM boots. Absent for none.
    pub fn expires(&self) -> PathBuf {
        self.dir.join("expires")
    }

    pub fn run_dir(&self) -> PathBuf {
        self.dir.join("run")
    }

    /// The control socket, while a supervisor is up.
    pub fn ctl_socket(&self) -> PathBuf {
        self.run_dir().join(enclo_ctl::files::CTL_SOCKET)
    }

    /// `vm.json`: what the VM is doing, while it is up.
    pub fn vm_state(&self) -> PathBuf {
        self.run_dir().join(enclo_ctl::files::VM_STATE)
    }

    /// `last.json`: how the last VM ended.
    pub fn last(&self) -> PathBuf {
        self.run_dir().join(enclo_ctl::files::LAST_SHUTDOWN)
    }

    /// The spec the supervisor of this boot was started with.
    pub fn vm_spec(&self) -> PathBuf {
        self.run_dir().join(enclo_ctl::files::SPEC)
    }

    /// What the supervisor and the VM process of this boot said. The one of
    /// the boot before is beside it, as `shim.log.1`.
    pub fn shim_log(&self) -> PathBuf {
        self.run_dir().join(enclo_ctl::files::SHIM_LOG)
    }

    pub fn execs(&self) -> PathBuf {
        self.dir.join("execs")
    }

    pub fn exec(&self, number: u64) -> ExecPaths {
        ExecPaths {
            dir: self.execs().join(number.to_string()),
        }
    }
}

/// The files of one command.
#[derive(Clone, Debug)]
pub struct ExecPaths {
    dir: PathBuf,
}

impl ExecPaths {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// What was asked, without the environment. The supervisor writes it
    /// when it takes the exec.
    pub fn request(&self) -> PathBuf {
        self.dir.join(enclo_ctl::files::REQUEST)
    }

    /// What enclo 0.1.0 started its shim with. Only its age is read now, as
    /// the time an old exec was started.
    pub fn old_spec(&self) -> PathBuf {
        self.dir.join("spec.json")
    }

    pub fn stdout(&self) -> PathBuf {
        self.dir.join("stdout")
    }

    pub fn stderr(&self) -> PathBuf {
        self.dir.join("stderr")
    }

    /// Appears, by a rename, when the command is over. Nothing is ever
    /// written to it afterwards.
    pub fn result(&self) -> PathBuf {
        self.dir.join(enclo_ctl::files::RESULT)
    }
}

/// The shim and the three images a sandbox boots from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dist {
    pub shim: PathBuf,
    pub system_image: PathBuf,
    /// Where the root image is. With `root_pin`, where it goes once it is
    /// downloaded, which `rootfs::ensure` does.
    pub root_image: PathBuf,
    /// The empty, formatted disk every new sandbox starts as a copy of.
    pub template: PathBuf,
    /// A release's pin of the root image it does not carry.
    pub root_pin: Option<PathBuf>,
}

impl Dist {
    /// A dist whose four files sit side by side in `dir`.
    pub fn in_dir(dir: &Path) -> Dist {
        Dist {
            shim: dir.join(SHIM),
            system_image: dir.join(SYSTEM_IMAGE),
            root_image: dir.join(ROOT_IMAGE),
            template: dir.join(TEMPLATE),
            root_pin: None,
        }
    }

    /// The layout of a release tree, and of its copy in the home:
    /// `libexec/enclo-shim`, with the images in `share/enclo`.
    pub fn in_release(dir: &Path) -> Dist {
        let share = dir.join("share").join("enclo");
        Dist {
            shim: dir.join("libexec").join(SHIM),
            system_image: share.join(SYSTEM_IMAGE),
            root_image: share.join(ROOT_IMAGE),
            template: share.join(TEMPLATE),
            root_pin: None,
        }
    }

    /// The same dist, with a release's pin in place of its root image when
    /// it carries no image but a pin. The image then goes to `images`, the
    /// home's directory for it, by its checksum.
    pub fn pinned(mut self, images: &Path) -> Result<Dist> {
        let pin = self.system_image.with_file_name(ROOT_PIN);
        if self.root_image.is_file() || !pin.is_file() {
            return Ok(self);
        }
        let text =
            fs::read_to_string(&pin).with_context(|| format!("reading {}", pin.display()))?;
        let parsed = enclo_image::remote::Pin::parse(&text)?;
        self.root_image = images.join(parsed.file_name());
        self.root_pin = Some(pin);
        Ok(self)
    }

    /// The layout of a source tree: the shim from cargo, the images from
    /// `guest/build.sh`.
    fn in_repo(repo: &Path) -> Dist {
        let out = repo.join("guest").join("out");
        Dist {
            shim: repo.join("target").join("release").join(SHIM),
            system_image: out.join(SYSTEM_IMAGE),
            root_image: out.join(ROOT_IMAGE),
            template: out.join(TEMPLATE),
            root_pin: None,
        }
    }

    pub fn files(&self) -> [&Path; 4] {
        [
            &self.shim,
            &self.system_image,
            &self.root_image,
            &self.template,
        ]
    }

    /// What should be here and is not. A pinned root image is downloaded
    /// when a sandbox first needs it, so only its pin has to be.
    fn missing(&self) -> Vec<String> {
        let pinned = self.root_pin.as_deref();
        self.files()
            .into_iter()
            .map(|path| match pinned {
                Some(pin) if path == self.root_image => pin,
                _ => path,
            })
            .filter(|path| !path.is_file())
            .map(|path| path.display().to_string())
            .collect()
    }

    /// Finds the dist the way the running `enclo` should: `ENCLO_DIST`, then
    /// the release this binary came in, copied to the home, then the one
    /// packaged with this binary, then the one `make install` put in the
    /// home, then the source tree this binary was built in.
    pub fn find(home: &Home) -> Result<Dist> {
        // Made absolute, like the home: these paths go into a spec that is
        // read by a process with a different working directory.
        let from_env = env::var_os("ENCLO_DIST")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .map(|dir| match env::current_dir() {
                Ok(cwd) if dir.is_relative() => cwd.join(dir),
                _ => dir,
            });
        let exe = env::current_exe().ok().and_then(|p| p.canonicalize().ok());
        Dist::locate(from_env.as_deref(), home, exe.as_deref())
            .map_err(|e| coded(Code::ImageNotFound, format!("{e:#}")))
    }

    /// The search itself, with everything it depends on passed in.
    pub fn locate(from_env: Option<&Path>, home: &Home, exe: Option<&Path>) -> Result<Dist> {
        if let Some(dir) = from_env {
            let dist = Dist::in_dir(dir).pinned(&home.root_images())?;
            let missing = dist.missing();
            if !missing.is_empty() {
                bail!(
                    "ENCLO_DIST is {} but {} is missing. Run `make install` in the enclo \
                     source tree, or unset ENCLO_DIST",
                    dir.display(),
                    missing.join(", ")
                );
            }
            return Ok(dist);
        }

        // A release this binary came in: copied to the home's dist on first
        // use, after its signed manifest is checked, and run from there.
        // Like a package below, it is this binary's own version.
        if let Some(release) = exe.and_then(enclo_release::Release::of_binary) {
            // The copy goes into a home that only this user can rearrange.
            home.ensure()?;
            let dir = release
                .install(&home.root().join("dist"), env!("CARGO_PKG_VERSION"))
                .context("preparing the runtime of this release")?;
            return Dist::in_release(&dir).pinned(&home.root_images());
        }

        // A package ships the binary and its runtime together, so they are
        // the same version. It comes before the home, where an older
        // `make install` may have left another one.
        if let Some(packaged) = exe.and_then(package_of) {
            let dist = Dist::in_dir(&packaged).pinned(&home.root_images())?;
            let missing = dist.missing();
            if !missing.is_empty() {
                bail!(
                    "the install at {} is incomplete: {} is missing. Install enclo again{}",
                    packaged.display(),
                    missing.join(", "),
                    if HAS_HOMEBREW_PACKAGE {
                        ", with `brew reinstall enclo` if Homebrew installed it"
                    } else {
                        ""
                    }
                );
            }
            return Ok(dist);
        }

        let installed = home.root().join("dist").join("current");
        if installed.exists() {
            let dist = Dist::in_dir(&installed).pinned(&home.root_images())?;
            let missing = dist.missing();
            if !missing.is_empty() {
                bail!(
                    "the install at {} is incomplete: {} is missing. Run `make install` in \
                     the enclo source tree",
                    installed.display(),
                    missing.join(", ")
                );
            }
            return Ok(dist);
        }

        // A development fallback: `cargo build` followed by `target/release/enclo`
        // works without an install.
        if let Some(repo) = exe.and_then(repo_of) {
            let dist = Dist::in_repo(&repo);
            let missing = dist.missing();
            if !missing.is_empty() {
                bail!(
                    "this enclo runs from the source tree {} and {} is missing. Run \
                     `make guest shim` there, or `make install`",
                    repo.display(),
                    missing.join(", ")
                );
            }
            return Ok(dist);
        }

        bail!(
            "the enclo runtime is not installed: {} does not exist. {}un `make install` in \
             the enclo source tree, or point ENCLO_DIST at a directory with {SHIM}, \
             {SYSTEM_IMAGE}, {ROOT_IMAGE} and {TEMPLATE}",
            installed.display(),
            if HAS_HOMEBREW_PACKAGE {
                "Install enclo with `brew install nsttt/enclo/enclo`, or r"
            } else {
                "R"
            }
        )
    }
}

/// Whether a Homebrew package of enclo exists for this machine. The cask is
/// for Apple Silicon Macs, so only there do the messages name `brew`.
pub const HAS_HOMEBREW_PACKAGE: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

/// How to install enclo again, for a message that ends by saying so.
pub fn reinstall_hint() -> &'static str {
    if HAS_HOMEBREW_PACKAGE {
        "with `brew reinstall enclo`, or with `make install` in the enclo source tree"
    } else {
        "with `make install` in the enclo source tree"
    }
}

/// Where a package keeps the dist of a binary at `<prefix>/bin/<name>`:
/// `<prefix>/libexec/enclo`. `exe` has to be the real file, with symlinks
/// resolved, because Homebrew's `bin/enclo` is a link into its own directory
/// for the version, and the dist is in that directory.
///
/// The directory counts only when it came with the binary. A `bin` of one's
/// own can sit in a directory where anyone may create a `libexec` beside it,
/// such as `/tmp`, and enclo starts the shim it finds. So `libexec` and
/// `libexec/enclo` both have to be real directories that belong to the
/// owner of the binary or to root, and that nobody else can write to.
/// Anything else is passed over, and the search goes on to the home.
fn package_of(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent()?;
    if bin.file_name()?.to_str()? != "bin" {
        return None;
    }
    let libexec = bin.parent()?.join("libexec");
    let package = libexec.join("enclo");
    #[cfg(windows)]
    {
        // No owners or modes to check: the directories must be real ones,
        // not links, and the install's ACL decides who may write to them.
        for dir in [&libexec, &package] {
            if !fs::symlink_metadata(dir).ok()?.is_dir() {
                return None;
            }
        }
        Some(package)
    }
    #[cfg(unix)]
    package_of_unix(exe, &libexec, &package)
}

#[cfg(unix)]
fn package_of_unix(exe: &Path, libexec: &Path, package: &Path) -> Option<PathBuf> {
    let owner = fs::metadata(exe).ok()?.uid();
    for dir in [libexec, package] {
        // Not followed: a link here could point anywhere.
        let meta = fs::symlink_metadata(dir).ok()?;
        let ours = meta.uid() == owner || meta.uid() == 0;
        if !meta.is_dir() || !ours || meta.permissions().mode() & 0o022 != 0 {
            return None;
        }
    }
    Some(package.to_path_buf())
}

/// The source tree a binary at `<repo>/target/{release,debug}/<name>` belongs
/// to, if that is where it sits.
fn repo_of(exe: &Path) -> Option<PathBuf> {
    let profile = exe.parent()?;
    let name = profile.file_name()?.to_str()?;
    if name != "release" && name != "debug" {
        return None;
    }
    let target = profile.parent()?;
    if target.file_name()?.to_str()? != "target" {
        return None;
    }
    Some(target.parent()?.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn fill(dist: &Dist) {
        for file in dist.files() {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"").unwrap();
        }
    }

    #[test]
    fn enclo_dist_wins_and_a_missing_file_is_named() {
        let tmp = TempDir::new("dist-env");
        let home = Home::at(tmp.path().join("home"));
        let dir = tmp.path().join("custom");
        fs::create_dir_all(&dir).unwrap();

        let err = Dist::locate(Some(&dir), &home, None).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("enclo-shim"), "{text}");
        assert!(text.contains("make install"), "{text}");

        fill(&Dist::in_dir(&dir));
        // An installed dist exists too, and is not the one chosen.
        fill(&Dist::in_dir(&home.root().join("dist/current")));
        assert_eq!(
            Dist::locate(Some(&dir), &home, None).unwrap(),
            Dist::in_dir(&dir)
        );
    }

    #[test]
    fn the_installed_dist_is_found_under_the_home() {
        let tmp = TempDir::new("dist-home");
        let home = Home::at(tmp.path());
        let current = tmp.path().join("dist/current");
        fill(&Dist::in_dir(&current));
        let dist = Dist::locate(None, &home, None).unwrap();
        assert_eq!(dist.template, current.join("sandbox-template.ext4"));

        fs::remove_file(current.join("rootfs.erofs")).unwrap();
        let text = format!("{:#}", Dist::locate(None, &home, None).unwrap_err());
        assert!(
            text.contains("rootfs.erofs") && text.contains("make install"),
            "{text}"
        );
    }

    #[test]
    fn a_packaged_dist_beside_the_binary_comes_before_the_home() {
        let tmp = TempDir::new("dist-package");
        let home = Home::at(tmp.path().join("home"));
        let prefix = tmp.path().join("Cellar/enclo/0.1.0");
        let exe = prefix.join("bin/enclo");
        let packaged = prefix.join("libexec/enclo");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"").unwrap();
        // An older `make install` left a dist in the home as well.
        fill(&Dist::in_dir(&home.root().join("dist/current")));

        // No package directory: the home's dist is the one.
        assert_eq!(
            Dist::locate(None, &home, Some(&exe)).unwrap(),
            Dist::in_dir(&home.root().join("dist/current"))
        );

        fill(&Dist::in_dir(&packaged));
        assert_eq!(
            Dist::locate(None, &home, Some(&exe)).unwrap(),
            Dist::in_dir(&packaged)
        );
        // ENCLO_DIST still wins over it.
        let custom = tmp.path().join("custom");
        fill(&Dist::in_dir(&custom));
        assert_eq!(
            Dist::locate(Some(&custom), &home, Some(&exe)).unwrap(),
            Dist::in_dir(&custom)
        );

        // A package with a file missing is an error, not a reason to use
        // the home's dist, which may be another version.
        fs::remove_file(packaged.join("sandbox-template.ext4")).unwrap();
        let text = format!("{:#}", Dist::locate(None, &home, Some(&exe)).unwrap_err());
        assert!(
            text.contains("sandbox-template.ext4") && text.contains("Install enclo again"),
            "{text}"
        );
        assert_eq!(text.contains("brew reinstall enclo"), HAS_HOMEBREW_PACKAGE);

        // Only a binary in a `bin` directory has a package beside it.
        let odd = prefix.join("tools/enclo");
        fs::create_dir_all(odd.parent().unwrap()).unwrap();
        fs::write(&odd, b"").unwrap();
        assert_eq!(
            Dist::locate(None, &home, Some(&odd)).unwrap(),
            Dist::in_dir(&home.root().join("dist/current"))
        );
    }

    // Unix paths and programs.
    #[cfg(unix)]
    #[test]
    fn a_release_whose_manifest_is_not_signed_by_a_trusted_key_is_refused() {
        // A release tree is found by its manifest. What it holds is used
        // only once that manifest's signature checks, which the
        // enclo-release crate tests. Here the signature is by no key, and
        // nothing else is used in its place: not the home's dist either.
        let tmp = TempDir::new("dist-release-unsigned");
        let home = Home::at(tmp.path().join("home"));
        fill(&Dist::in_dir(&home.root().join("dist/current")));
        let root = tmp.path().join("release");
        let exe = root.join("bin/enclo");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"").unwrap();
        let manifest = root.join(enclo_release::install::MANIFEST);
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&manifest, format!("{}  bin/enclo\n", "0".repeat(64))).unwrap();
        fs::write(
            root.join(enclo_release::install::SIGNATURE),
            format!("enclo-signature-v1 0000000000000000 {}\n", "0".repeat(128)),
        )
        .unwrap();
        let text = format!("{:#}", Dist::locate(None, &home, Some(&exe)).unwrap_err());
        assert!(
            text.contains("preparing the runtime of this release")
                && text.contains("does not trust"),
            "{text}"
        );
        assert!(
            !home
                .root()
                .join("dist")
                .join(env!("CARGO_PKG_VERSION"))
                .exists()
        );
        assert_eq!(
            Dist::in_release(Path::new("/r")).shim,
            Path::new("/r/libexec/enclo-shim")
        );
        assert_eq!(
            Dist::in_release(Path::new("/r")).template,
            Path::new("/r/share/enclo/sandbox-template.ext4")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_package_directory_someone_else_could_have_made_is_passed_over() {
        let tmp = TempDir::new("dist-package-foreign");
        let home = Home::at(tmp.path().join("home"));
        let in_home = Dist::in_dir(&home.root().join("dist/current"));
        fill(&in_home);
        let prefix = tmp.path().join("shared");
        let exe = prefix.join("bin/enclo");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"").unwrap();
        let libexec = prefix.join("libexec");
        let packaged = libexec.join("enclo");
        fill(&Dist::in_dir(&packaged));
        let located = || Dist::locate(None, &home, Some(&exe)).unwrap();
        assert_eq!(located(), Dist::in_dir(&packaged));

        // Writable by others, at either level: not the package's any more.
        for dir in [&packaged, &libexec] {
            for mode in [0o775, 0o757] {
                fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
                assert_eq!(located(), in_home, "{} at {mode:o}", dir.display());
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(located(), Dist::in_dir(&packaged));
        }

        // A link in place of the directory is not followed.
        let real = tmp.path().join("elsewhere");
        fs::rename(&packaged, &real).unwrap();
        std::os::unix::fs::symlink(&real, &packaged).unwrap();
        assert_eq!(located(), in_home);

        // An empty directory there no longer blocks the home's dist either,
        // once it is not one the binary's owner alone controls.
        fs::remove_file(&packaged).unwrap();
        fs::create_dir(&packaged).unwrap();
        fs::set_permissions(&packaged, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(located(), in_home);
    }

    // Unix paths and programs.
    #[cfg(unix)]
    #[test]
    fn a_binary_in_a_source_tree_falls_back_to_that_tree() {
        let tmp = TempDir::new("dist-repo");
        let home = Home::at(tmp.path().join("home"));
        let repo = tmp.path().join("repo");
        let exe = repo.join("target/debug/enclo");
        fill(&Dist::in_repo(&repo));

        let dist = Dist::locate(None, &home, Some(&exe)).unwrap();
        // Always the release shim, whichever profile the CLI was built in.
        assert_eq!(dist.shim, repo.join("target/release/enclo-shim"));
        assert_eq!(dist.root_image, repo.join("guest/out/rootfs.erofs"));

        // A binary anywhere else gets no fallback.
        let elsewhere = tmp.path().join("bin/enclo");
        let text = format!(
            "{:#}",
            Dist::locate(None, &home, Some(&elsewhere)).unwrap_err()
        );
        assert!(text.contains("make install"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_home_others_can_write_to_is_refused_and_a_private_one_is_made() {
        let tmp = TempDir::new("home-private");
        let home = Home::at(tmp.path().join("fresh"));
        // Nothing there yet: nothing to object to, and then it is made.
        home.check_private().unwrap();
        home.ensure().unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(home.root()), 0o700);
        assert_eq!(mode(&home.sandboxes()), 0o700);

        // A home that is readable by others is fine. Sandboxes are private.
        fs::set_permissions(home.root(), fs::Permissions::from_mode(0o755)).unwrap();
        home.ensure().unwrap();

        for (dir, mode) in [
            (home.root().to_path_buf(), 0o777),
            (home.root().to_path_buf(), 0o775),
            (home.sandboxes(), 0o777),
            (home.sandboxes(), 0o702),
        ] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            let text = format!("{:#}", home.ensure().unwrap_err());
            assert!(text.contains("written to by other users"), "{text}");
            assert!(text.contains("chmod 0700"), "{text}");
            assert!(text.contains(&dir.display().to_string()), "{text}");
            assert_eq!(text, format!("{:#}", home.check_private().unwrap_err()));
            // Refused, and left as it was found.
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                mode
            );
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        home.ensure().unwrap();
    }

    #[test]
    fn nothing_found_names_make_install() {
        let tmp = TempDir::new("dist-none");
        let home = Home::at(tmp.path());
        let text = format!("{:#}", Dist::locate(None, &home, None).unwrap_err());
        assert!(text.contains("un `make install` in the enclo"), "{text}");
        // The cask is for Apple Silicon Macs, so only there is it offered.
        assert_eq!(text.contains("brew install"), HAS_HOMEBREW_PACKAGE);
    }

    #[test]
    fn sandbox_paths_follow_the_layout() {
        let home = Home::at("/h");
        let id = SandboxId::parse("sb_abcdefgh").unwrap();
        let sandbox = home.sandbox(&id);
        assert_eq!(
            sandbox.disk(),
            Path::new("/h/sandboxes/sb_abcdefgh/disk.ext4")
        );
        assert_eq!(sandbox.run_dir(), Path::new("/h/sandboxes/sb_abcdefgh/run"));
        assert_eq!(
            sandbox.exec(7).result(),
            Path::new("/h/sandboxes/sb_abcdefgh/execs/7/result.json")
        );
        assert_eq!(
            sandbox.exec(7).request(),
            Path::new("/h/sandboxes/sb_abcdefgh/execs/7/request.json")
        );
        assert_eq!(
            sandbox.ctl_socket(),
            Path::new("/h/sandboxes/sb_abcdefgh/run/ctl.sock")
        );
        assert_eq!(
            sandbox.vm_spec(),
            Path::new("/h/sandboxes/sb_abcdefgh/run/spec.json")
        );
        assert_eq!(
            (sandbox.vm_state(), sandbox.last(), sandbox.shim_log()),
            (
                PathBuf::from("/h/sandboxes/sb_abcdefgh/run/vm.json"),
                PathBuf::from("/h/sandboxes/sb_abcdefgh/run/last.json"),
                PathBuf::from("/h/sandboxes/sb_abcdefgh/run/shim.log"),
            )
        );
        assert_eq!(sandbox.used(), Path::new("/h/sandboxes/sb_abcdefgh/used"));
    }
}
