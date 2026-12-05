//! `enclo deploy <ssh-destination>`: installs enclo on another machine and
//! makes it a context of this one. The other machine can be Linux x86-64
//! with KVM, an Apple silicon Mac, or Windows x86-64 with the Windows
//! Hypervisor Platform, and this one any of the three.
//!
//! Everything goes over the user's own `ssh`, and the host needs no
//! outbound access. In order, each step stopping the deploy when it fails:
//!
//! 1. **Preflight**, read-only. A POSIX `sh` says what a Linux host or a
//!    Mac is; a host where that fails or says Windows is asked again
//!    through PowerShell. A script for Windows goes in a tar that Windows'
//!    own `tar` unpacks, and `powershell -File` runs it, which cmd and
//!    PowerShell start alike, whichever sshd's DefaultShell is. Linux needs x86-64, `/dev/kvm`, systemd, root
//!    or sudo without a password, and glibc 2.34 or newer; a Mac arm64 and
//!    Hypervisor.framework; Windows x86-64 and the Windows Hypervisor
//!    Platform.
//! 2. **The release** of the host's platform, `--artifact` or downloaded
//!    for this client's version, is checked here against its signed
//!    manifest with the key compiled into this binary, and only then sent.
//!    The host checks that it arrived whole against its SHA-256.
//! 3. **Install.** On Linux, as root: the `enclo` user and group, the
//!    release under `/opt/enclo/<version>`, `/usr/local/bin/enclo`,
//!    `/var/lib/enclo` for the daemon's sandboxes, and the `enclod` unit,
//!    restarted so an upgrade takes. `KillMode=process` leaves running
//!    sandboxes to the new daemon, which adopts them. On a Mac and on
//!    Windows, as the login user and the way the platform's install script
//!    does: `~/.local/lib/enclo/<version>` linked from `~/.local/bin/enclo`,
//!    or `%LOCALAPPDATA%\Programs\enclo\<version>` behind the junction
//!    `current`. There the daemon is that user's own, started on demand by
//!    the first request, as on a workstation.
//! 4. **Access.** On Linux the login user, unless root, and each `--grant`
//!    join the `enclo` group. A key made for this host under
//!    `~/.enclo/keys/` goes into the login user's `authorized_keys` with
//!    `restrict` and a forced `enclo dial-stdio`, so it reaches the daemon
//!    and gets no shell. On Windows a member of Administrators has its
//!    keys in `administrators_authorized_keys`, as sshd's stock
//!    configuration says. `--no-key` uses the user's own SSH identity
//!    instead.
//! 5. **Checks.** `enclo doctor` on the host, then a sandbox through the
//!    new context that runs `uname -m`.
//!
//! Then the context is saved and made current, unless `--no-use`.
//! `--remove` takes it all off the host again, and `--purge` its data too:
//! on Linux the user, group and key line as well, and on a Mac or Windows
//! the home only when deploy is why it is there. `--dry-run` runs the
//! preflight and says what the rest would do.
//!
//! Until the release carries its own `mkfs.erofs`, the Linux install adds
//! the distribution's erofs-utils when it is missing, so the host can pull
//! OCI images; that needs the host's package manager to reach its mirror.
//!
//! What it leaves out: `--fence`, the host firewall, which arrives with
//! Linux confinement; `--grant` off Linux, where the daemon is one user's;
//! Linux arm64; and Linux hosts without systemd.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use enclo_api::context::{Contexts, Remote};

use crate::error::{Code, coded};
use crate::home::Home;

/// The newest glibc a host may lack: what the Linux release is linked to.
const GLIBC_BASELINE: (u32, u32) = (2, 34);
/// Where the release goes on a Linux host, and the daemon's home.
const OPT: &str = "/opt/enclo";
const DATA: &str = "/var/lib/enclo";
const BIN: &str = "/usr/local/bin/enclo";
const UNIT: &str = "/etc/systemd/system/enclod.service";

const MAC_INSTALL: &str = include_str!("deploy/mac-install.sh");
const MAC_REMOVE: &str = include_str!("deploy/mac-remove.sh");
const WINDOWS_PROBE: &str = include_str!("deploy/windows-probe.ps1");
const WINDOWS_INSTALL: &str = include_str!("deploy/windows-install.ps1");
const WINDOWS_REMOVE: &str = include_str!("deploy/windows-remove.ps1");

/// What `enclo deploy` was asked to do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub destination: String,
    pub port: Option<u16>,
    pub name: Option<String>,
    pub no_use: bool,
    pub dry_run: bool,
    pub artifact: Option<PathBuf>,
    pub no_key: bool,
    pub grants: Vec<String>,
    pub remove: bool,
    pub purge: bool,
    pub fence: bool,
}

/// The kinds of host enclo deploys to, one per release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Linux,
    Mac,
    Windows,
}

impl Platform {
    /// The release's platform, as its file and directory are named.
    fn release(self) -> &'static str {
        match self {
            Platform::Linux => "linux-x86_64",
            Platform::Mac => "darwin-arm64",
            Platform::Windows => "windows-x86_64",
        }
    }

    fn archive(self) -> &'static str {
        match self {
            Platform::Linux | Platform::Mac => "tar.gz",
            Platform::Windows => "zip",
        }
    }

    /// What `uname -m` says in a sandbox there.
    fn guest_arch(self) -> &'static str {
        match self {
            Platform::Linux | Platform::Windows => "x86_64",
            Platform::Mac => "aarch64",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Platform::Linux => "Linux x86-64",
            Platform::Mac => "macOS arm64",
            Platform::Windows => "Windows x86-64",
        }
    }
}

/// What the preflight found.
#[derive(Clone, Debug, Default)]
struct Host {
    /// `uname -s`, or `Windows`.
    os: String,
    /// `uname -m`, with Windows' AMD64 and ARM64 said the same way.
    arch: String,
    /// The hypervisor. Linux: `/dev/kvm` is `missing`, `present` or
    /// `usable`. macOS: `kern.hv_support`, `1` or `0`. Windows: the
    /// Windows Hypervisor Platform is `missing`, `off` or `usable`.
    hv: String,
    systemd: bool,
    uid: u32,
    sudo: bool,
    user: String,
    glibc: String,
    /// The login user's home, or `%USERPROFILE%`.
    home: String,
    /// The macOS version, or Windows' build number.
    release: String,
    /// Windows: `%LOCALAPPDATA%\Programs`.
    programs: String,
    /// Windows: the login is in Administrators, so sshd reads its keys from
    /// `administrators_authorized_keys`.
    admin_keys: bool,
    /// Windows: the session holds an administrator's token, which writing
    /// that file needs.
    elevated: bool,
    /// Windows: sshd's DefaultShell, which runs a forced command.
    shell: String,
}

impl Host {
    fn platform(&self) -> Option<Platform> {
        match self.os.as_str() {
            "Linux" => Some(Platform::Linux),
            "Darwin" => Some(Platform::Mac),
            "Windows" => Some(Platform::Windows),
            _ => None,
        }
    }

    /// One line of what the preflight found, for the person deploying.
    fn summary(&self, destination: &str) -> String {
        match self.platform() {
            Some(Platform::Mac) => format!(
                "{destination} as {}: macOS {} {}, Hypervisor.framework {}",
                self.user,
                self.release,
                self.arch,
                if self.hv == "1" { "yes" } else { "no" }
            ),
            Some(Platform::Windows) => format!(
                "{destination} as {}: Windows build {} {}, Windows Hypervisor Platform {}, \
                 administrator {}",
                self.user,
                self.release,
                self.arch,
                self.hv,
                if self.admin_keys { "yes" } else { "no" }
            ),
            _ => format!(
                "{destination} as {}: {} {}, glibc {}, /dev/kvm {}, systemd {}",
                self.user,
                self.os,
                self.arch,
                self.glibc,
                self.hv,
                if self.systemd { "yes" } else { "no" }
            ),
        }
    }

    /// What `ssh` runs there to reach the daemon when no forced command
    /// does: `enclo dial-stdio`, by its full path where `enclo` may not be
    /// on the PATH of a command run over SSH.
    fn dial_command(&self, platform: Platform) -> Option<String> {
        match platform {
            Platform::Linux => None,
            Platform::Mac => Some(format!(
                "{} dial-stdio",
                shell_quote(&format!("{}/.local/bin/enclo", self.home))
            )),
            Platform::Windows => {
                let exe = format!("{}\\enclo\\current\\bin\\enclo.exe", self.programs);
                Some(windows_command(&exe, &self.shell))
            }
        }
    }
}

/// `exe dial-stdio` as the Windows shell `shell` reads it.
fn windows_command(exe: &str, shell: &str) -> String {
    let shell = shell.to_ascii_lowercase();
    if shell.ends_with("powershell.exe") || shell.ends_with("pwsh.exe") {
        format!("& {} dial-stdio", powershell_quote(exe))
    } else if exe.contains(' ') {
        format!("\"{exe}\" dial-stdio")
    } else {
        format!("{exe} dial-stdio")
    }
}

pub fn run(options: Options) -> Result<u8> {
    if options.fence {
        return Err(coded(
            Code::NotSupported,
            "--fence is not built yet: it arrives with Linux confinement",
        ));
    }
    if options.purge && !options.remove {
        bail!("--purge goes with --remove");
    }
    let home = Home::from_env()?;
    let name = match &options.name {
        Some(name) => name.clone(),
        None => default_name(&options.destination),
    };
    enclo_api::context::check_name(&name)?;
    let ssh = Ssh {
        destination: options.destination.clone(),
        port: options.port,
        scratch: Scratch::new()?,
    };

    step("preflight");
    let host = preflight(&ssh)?;
    say(&host.summary(&options.destination));
    let platform = check_host(&host)?;
    if platform != Platform::Linux && !options.grants.is_empty() {
        return Err(coded(
            Code::NotSupported,
            format!(
                "--grant is for Linux hosts. On {} the daemon is {}'s own, as on a workstation",
                platform.describe(),
                host.user
            ),
        ));
    }

    if options.remove {
        return remove(&ssh, &host, platform, &name, &options, &home);
    }

    step("the release");
    let artifact = match &options.artifact {
        Some(path) => path.clone(),
        None => download(&home, platform)?,
    };
    // Checked, hashed and sent as one private copy, so what the host gets is
    // what passed the signature check.
    let snapshot = ssh
        .scratch
        .path()
        .join(format!("release.{}", platform.archive()));
    fs::copy(&artifact, &snapshot).with_context(|| format!("copying {}", artifact.display()))?;
    let version = verify_artifact(&snapshot, &ssh.scratch.path().join("tree"), platform)
        .with_context(|| format!("checking {}", artifact.display()))?;
    say(&format!(
        "{} is enclo {version} for {}, and its signature is good",
        artifact.display(),
        platform.describe()
    ));

    let key = if options.no_key {
        None
    } else {
        Some(ensure_key(&home, &name)?)
    };
    if platform == Platform::Windows && key.is_some() && host.admin_keys && !host.elevated {
        return Err(coded(
            Code::PolicyDenied,
            format!(
                "{} is an administrator, so sshd reads its keys from \
                 administrators_authorized_keys, and this session cannot write that file. Log in \
                 with an elevated session, or deploy with --no-key",
                host.user
            ),
        ));
    }
    if options.dry_run {
        say(&format!(
            "would {}{}, run enclo doctor there, and save the context {name}{}",
            match platform {
                Platform::Linux => format!(
                    "install enclo {version} in {OPT}/{version}, link {BIN}, run enclod from \
                     {UNIT} as the enclo user with {DATA}, add {} to the enclo group",
                    grantees(&host, &options.grants).join(", ")
                ),
                Platform::Mac => format!(
                    "install enclo {version} in {}/.local/lib/enclo/{version} for {}, link \
                     {}/.local/bin/enclo",
                    host.home, host.user, host.home
                ),
                Platform::Windows => format!(
                    "install enclo {version} in {}\\enclo\\{version} for {}, as \
                     {}\\enclo\\current",
                    host.programs, host.user, host.programs
                ),
            },
            if key.is_some() {
                ", authorize a key that can only reach the daemon"
            } else {
                ""
            },
            if options.no_use {
                ""
            } else {
                " as the current one"
            }
        ));
        return Ok(0);
    }

    step("sending the release");
    let sha256 = enclo_release::manifest::to_hex(&enclo_release::manifest::sha256_file(&snapshot)?);
    let upload = format!(
        "enclo-{version}-{}.{}",
        std::process::id(),
        platform.archive()
    );
    match platform {
        Platform::Linux | Platform::Mac => {
            ssh.run_script(
                &format!(
                    "umask 077 && cat > {}",
                    shell_quote(&format!("/tmp/{upload}"))
                ),
                "",
                Some(&snapshot),
            )?;
        }
        Platform::Windows => {
            // As a tar of one file, for Windows' own tar: see
            // `Ssh::powershell_output`. It lands in the login's home, where
            // the install script takes it from.
            let wrapped = wrap_in_tar(&snapshot, &upload, ssh.scratch.path())?;
            ssh.run_script(
                &format!("tar -xf - -C {}", windows_arg(&host.home)),
                "",
                Some(&wrapped),
            )?;
        }
    }

    step("installing");
    let pubkey = match &key {
        Some(key) => Some(
            fs::read_to_string(key.with_extension("pub"))
                .with_context(|| format!("reading {}.pub", key.display()))?
                .trim()
                .to_owned(),
        ),
        None => None,
    };
    match platform {
        Platform::Linux => {
            let root_prefix = if host.uid == 0 { "" } else { "sudo -n " };
            let script = install_script(&InstallVars {
                tarball: format!("/tmp/{upload}"),
                sha256,
                version: version.clone(),
                name: name.clone(),
                grantees: grantees(&host, &options.grants),
                login_user: host.user.clone(),
                pubkey,
            });
            ssh.run_script(&format!("{root_prefix}sh -s"), &script, None)?;
        }
        Platform::Mac => {
            let script = fill(
                MAC_INSTALL,
                &[
                    ("TARBALL", shell_quote(&format!("/tmp/{upload}"))),
                    ("SHA256", shell_quote(&sha256)),
                    ("VERSION", shell_quote(&version)),
                    ("NAME", shell_quote(&name)),
                    ("PUBKEY", shell_quote(pubkey.as_deref().unwrap_or(""))),
                ],
            );
            ssh.run_script("sh -s", &script, None)?;
        }
        Platform::Windows => {
            let script = fill(
                WINDOWS_INSTALL,
                &[
                    ("VERSION", powershell_quote(&version)),
                    ("NAME", powershell_quote(&name)),
                    ("PUBKEY", powershell_quote(pubkey.as_deref().unwrap_or(""))),
                    ("UPLOAD", powershell_quote(&upload)),
                    ("SHA256", powershell_quote(&sha256)),
                    (
                        "ADMINKEYS",
                        if host.admin_keys { "$true" } else { "$false" }.to_owned(),
                    ),
                ],
            );
            ssh.run_powershell(&script)?;
        }
    }

    step("saving the context");
    let mut contexts = Contexts::load(home.root())?;
    contexts.add(
        &name,
        Remote {
            ssh: options.destination.clone(),
            port: options.port,
            key: key.clone(),
            remote_command: host.dial_command(platform),
            arch: Some(host.arch.clone()),
        },
    )?;
    if !options.no_use {
        contexts.use_context(&name)?;
    }
    contexts.save(home.root())?;

    step("smoke test");
    smoke_test(&home, &name, &options.destination, platform)?;
    println!(
        "deployed enclo {version} to {}{}",
        options.destination,
        if options.no_use {
            format!(". `enclo use {name}` sends commands and new harness sessions there")
        } else {
            format!(
                ", and the context {name} is current: new harness sessions run their sandboxes there"
            )
        }
    );
    Ok(0)
}

/// A sandbox through the new context, which has to say the host's guest
/// architecture.
fn smoke_test(home: &Home, name: &str, destination: &str, platform: Platform) -> Result<()> {
    let program = std::env::current_exe().context("finding this program")?;
    let (client, _) = enclo_api::connect::resolve(home.root(), &program, Some(name))?;
    let node = client
        .node()
        .context("asking the deployed daemon for its node")?;
    say(&format!(
        "the daemon on {destination} is enclo {}, {} {}, {} vCPUs and {} MiB for sandboxes",
        node.version, node.os, node.arch, node.capacity.cpus, node.capacity.memory_mib
    ));
    let sandbox = client.create(
        &enclo_api::types::CreateSandbox {
            labels: [("made-by".to_owned(), "deploy".to_owned())].into(),
            ttl: Some("600".to_owned()),
            ..Default::default()
        },
        true,
        true,
    )?;
    let ran = client.run(
        &sandbox.id,
        &enclo_api::types::RunExec {
            argv: vec!["uname".to_owned(), "-m".to_owned()],
            ..Default::default()
        },
    );
    let _ = client.delete(&sandbox.id, true);
    let output = ran.context("running uname -m in a sandbox on the host")?;
    let printed = enclo_daemon::views::bytes_of(&output.stdout.head)
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
        .unwrap_or_default();
    say(&format!("a sandbox there printed {printed}"));
    if printed != platform.guest_arch() {
        bail!(
            "the smoke test printed {printed:?}, not {}",
            platform.guest_arch()
        );
    }
    Ok(())
}

/// `--remove`: what deploy installed, off the host, and the context off
/// this machine.
fn remove(
    ssh: &Ssh,
    host: &Host,
    platform: Platform,
    name: &str,
    options: &Options,
    home: &Home,
) -> Result<u8> {
    if options.dry_run {
        let what = match platform {
            Platform::Linux => format!(
                "stop enclod, remove {UNIT}, {OPT} and {BIN}{}",
                if options.purge {
                    format!(", and {DATA}, the enclo user and group and the key line")
                } else {
                    String::new()
                }
            ),
            Platform::Mac | Platform::Windows => format!(
                "remove the versions deploy installed for {} and the key line{}",
                host.user,
                if options.purge {
                    ", and the home if deploy made it"
                } else {
                    ""
                }
            ),
        };
        say(&format!("would {what}"));
        return Ok(0);
    }
    step("removing");
    match platform {
        Platform::Linux => {
            let root_prefix = if host.uid == 0 { "" } else { "sudo -n " };
            let script = remove_script(name, options.purge);
            ssh.run_script(&format!("{root_prefix}sh -s"), &script, None)?;
        }
        Platform::Mac => {
            let script = fill(
                MAC_REMOVE,
                &[
                    ("NAME", shell_quote(name)),
                    ("PURGE", if options.purge { "yes" } else { "no" }.to_owned()),
                ],
            );
            ssh.run_script("sh -s", &script, None)?;
        }
        Platform::Windows => {
            let script = fill(
                WINDOWS_REMOVE,
                &[
                    ("NAME", powershell_quote(name)),
                    (
                        "PURGE",
                        if options.purge { "$true" } else { "$false" }.to_owned(),
                    ),
                ],
            );
            ssh.run_powershell(&script)?;
        }
    }
    let mut contexts = Contexts::load(home.root())?;
    if contexts.contexts.contains_key(name) {
        let removed = contexts.remove(name)?;
        contexts.save(home.root())?;
        if let Some(key) = removed.key.filter(|_| options.purge) {
            let _ = fs::remove_file(&key);
            let _ = fs::remove_file(key.with_extension("pub"));
        }
        say(&format!("removed the context {name}"));
    }
    say("done");
    Ok(0)
}

fn step(what: &str) {
    eprintln!("==> {what}");
}

fn say(what: &str) {
    eprintln!("    {what}");
}

/// A context name from a destination: its host, without the user, the
/// domain or anything a name cannot hold.
fn default_name(destination: &str) -> String {
    let host = destination.rsplit('@').next().unwrap_or(destination);
    let host = host
        .trim_start_matches('[')
        .split([']', ':'])
        .next()
        .unwrap_or(host);
    let first = if host.parse::<std::net::IpAddr>().is_ok() {
        host
    } else {
        host.split('.').next().unwrap_or(host)
    };
    let name: String = first
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if name.is_empty() || name == "local" {
        "remote".to_owned()
    } else {
        name
    }
}

fn grantees(host: &Host, grants: &[String]) -> Vec<String> {
    let mut users = Vec::new();
    if host.uid != 0 {
        users.push(host.user.clone());
    }
    for user in grants {
        if !users.contains(user) {
            users.push(user.clone());
        }
    }
    users
}

/// The user's own `ssh` to the host.
struct Ssh {
    destination: String,
    port: Option<u16>,
    /// Where deploy keeps what it sends, its own and no one else's.
    scratch: Scratch,
}

/// A directory made new for this deploy, that only its user can enter, and
/// removed with everything in it at the end. Nothing in it is a name another
/// user of a shared temporary directory could have put there first.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Scratch> {
        let base = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        for attempt in 0..100u32 {
            let dir = base.join(format!(
                "enclo-deploy-{}-{nanos:x}-{attempt}",
                std::process::id()
            ));
            match crate::files::create_private_dir(&dir) {
                Ok(()) => return Ok(Scratch(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("creating {}", dir.display()));
                }
            }
        }
        bail!(
            "could not make a directory of deploy's own in {}",
            base.display()
        )
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Ssh {
    fn command(&self, remote: &str) -> Command {
        let mut command =
            Command::new(std::env::var_os("ENCLO_SSH").unwrap_or_else(|| "ssh".into()));
        command.args(["-T", "-o", "BatchMode=yes"]);
        if let Some(port) = self.port {
            command.arg("-p").arg(port.to_string());
        }
        command.arg("--").arg(&self.destination).arg(remote);
        command
    }

    /// Runs `remote` on the host with `script`, or the file `stdin_file`,
    /// on its standard input, and returns how it ended. A file is handed to
    /// `ssh` as it is, not copied through a pipe.
    fn output(&self, remote: &str, script: &str, stdin_file: Option<&Path>) -> Result<Output> {
        let stdin = match stdin_file {
            Some(path) => Stdio::from(
                fs::File::open(path).with_context(|| format!("opening {}", path.display()))?,
            ),
            None => Stdio::piped(),
        };
        let mut child = self
            .command(remote)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting ssh")?;
        // Written from a thread of its own, so a host that prints a lot
        // before it reads all of its input cannot stall both sides.
        let writer = child.stdin.take().map(|mut pipe| {
            let script = script.as_bytes().to_vec();
            std::thread::spawn(move || pipe.write_all(&script))
        });
        let output = child.wait_with_output()?;
        if let Some(writer) = writer {
            let sent = writer
                .join()
                .map_err(|_| anyhow!("the thread sending to the host panicked"))?;
            if output.status.success() {
                sent.context("sending to the host")?;
            }
        }
        Ok(output)
    }

    /// [`Ssh::output`], its output passed through. Fails with what it
    /// printed last when it fails.
    fn run_script(&self, remote: &str, script: &str, stdin_file: Option<&Path>) -> Result<String> {
        let output = self.output(remote, script, stdin_file)?;
        self.report(what_ran(remote), &output)
    }

    /// Runs PowerShell `script` on a Windows host, as a file.
    ///
    /// The script cannot come on PowerShell's standard input: over
    /// Windows' sshd, Windows PowerShell stops reading one of more than a
    /// few KiB and waits forever. Nor on its command line, which cmd cuts
    /// at 8191 characters. So Windows' own tar unpacks it into the login's
    /// home, where both cmd and PowerShell start a command, and PowerShell
    /// runs it from there. It deletes itself as it starts.
    fn powershell_output(&self, script: &str) -> Result<Output> {
        let name = format!(".enclo-deploy-{}.ps1", std::process::id());
        let local = self.scratch.path().join(&name);
        // With its byte order mark, Windows PowerShell reads it as UTF-8.
        let text = format!(
            "\u{feff}Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue\n{script}"
        );
        fs::write(&local, text).with_context(|| format!("writing {}", local.display()))?;
        let tar = wrap_in_tar(&local, &name, self.scratch.path())?;
        let unpacked = self.output("tar -xf -", "", Some(&tar))?;
        if !unpacked.status.success() {
            return Ok(unpacked);
        }
        self.output(
            &format!("powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File {name}"),
            "",
            None,
        )
    }

    /// [`Ssh::powershell_output`], passed through as [`Ssh::run_script`]
    /// does.
    fn run_powershell(&self, script: &str) -> Result<String> {
        let output = self.powershell_output(script)?;
        self.report("powershell", &output)
    }

    fn report(&self, what: &str, output: &Output) -> Result<String> {
        let out = String::from_utf8_lossy(&output.stdout).into_owned();
        let err = String::from_utf8_lossy(&output.stderr).into_owned();
        for line in out
            .lines()
            .filter(|l| l.starts_with("    ") || l.starts_with("enclo"))
        {
            eprintln!("{}", line.trim_end());
        }
        if !output.status.success() {
            bail!(
                "{what} on {} failed ({}): {}",
                self.destination,
                output.status,
                last_lines(&err, &out)
            );
        }
        Ok(out)
    }
}

/// A remote command, named for a message.
fn what_ran(remote: &str) -> &str {
    remote.split_whitespace().next().unwrap_or(remote)
}

/// The last lines a failed command printed, without ssh's notices or the
/// CLIXML Windows PowerShell writes its progress in.
fn last_lines(err: &str, out: &str) -> String {
    let lines: Vec<&str> = err
        .lines()
        .chain(out.lines())
        .map(str::trim_end)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("** ")
                && !l.starts_with("#< CLIXML")
                && !l.starts_with("<Objs ")
        })
        .collect();
    lines[lines.len().saturating_sub(6)..].join(" | ")
}

/// `path` as one argument of a native command, the same in cmd and in
/// PowerShell.
fn windows_arg(path: &str) -> String {
    format!("\"{}\"", path.replace('"', ""))
}

/// A tar holding `file` as `name` alone, in `dir`.
fn wrap_in_tar(file: &Path, name: &str, dir: &Path) -> Result<PathBuf> {
    let tar = dir.join(format!("{name}.tar"));
    let size = fs::metadata(file)
        .with_context(|| format!("reading {}", file.display()))?
        .len();
    let mut input = fs::File::open(file).with_context(|| format!("opening {}", file.display()))?;
    let out = fs::File::create(&tar).with_context(|| format!("creating {}", tar.display()))?;
    let mut writer = enclo_tar::Writer::new(std::io::BufWriter::new(out));
    writer.file(name.as_bytes(), 0o600, 0, size, &mut input)?;
    writer.finish()?;
    Ok(tar)
}

/// `text` as one PowerShell string, literal.
fn powershell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// `template` with each `@KEY@` replaced by its value.
fn fill(template: &str, values: &[(&str, String)]) -> String {
    let mut text = template.to_owned();
    for (key, value) in values {
        text = text.replace(&format!("@{key}@"), value);
    }
    text
}

const POSIX_PROBE: &str = r#"
echo "os=$(uname -s)"
echo "arch=$(uname -m)"
echo "uid=$(id -u)"
echo "user=$(id -un)"
echo "home=$HOME"
if [ "$(uname -s)" = Darwin ]; then
    echo "hv=$(sysctl -n kern.hv_support 2>/dev/null)"
    echo "release=$(sw_vers -productVersion 2>/dev/null)"
else
    if [ ! -e /dev/kvm ]; then echo "hv=missing"
    elif [ -r /dev/kvm ] && [ -w /dev/kvm ]; then echo "hv=usable"
    else echo "hv=present"; fi
    if [ -d /run/systemd/system ]; then echo "systemd=yes"; else echo "systemd=no"; fi
    if [ "$(id -u)" = 0 ] || sudo -n true 2>/dev/null; then echo "sudo=yes"; else echo "sudo=no"; fi
    echo "glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')"
fi
"#;

fn preflight(ssh: &Ssh) -> Result<Host> {
    let unreachable = |e: anyhow::Error| {
        coded(
            Code::Unavailable,
            format!(
                "{e:#}. Check that `ssh {}` logs in without a prompt",
                ssh.destination
            ),
        )
    };
    // A POSIX shell first: Linux and macOS. ssh itself failing is 255.
    let posix = ssh.output("sh -s", POSIX_PROBE, None)?;
    if posix.status.code() == Some(255) {
        return Err(unreachable(anyhow!(
            "ssh to {} failed: {}",
            ssh.destination,
            last_lines(&String::from_utf8_lossy(&posix.stderr), "")
        )));
    }
    let said = String::from_utf8_lossy(&posix.stdout).into_owned();
    let host = parse_host(&said);
    if posix.status.success() && matches!(host.platform(), Some(Platform::Linux | Platform::Mac)) {
        return Ok(host);
    }
    // No `sh`, or one that says Windows, as Git's does: PowerShell.
    let windows = ssh.powershell_output(WINDOWS_PROBE)?;
    let found = parse_host(&String::from_utf8_lossy(&windows.stdout));
    if windows.status.success() && found.platform() == Some(Platform::Windows) {
        return Ok(found);
    }
    if posix.status.success() {
        // A POSIX system that is neither: check_host says so.
        return Ok(host);
    }
    Err(unreachable(anyhow!(
        "the host answered neither as a POSIX system nor as Windows: {}",
        last_lines(
            &String::from_utf8_lossy(&posix.stderr),
            &String::from_utf8_lossy(&windows.stderr)
        )
    )))
}

/// The `key=value` lines of a probe.
fn parse_host(said: &str) -> Host {
    let mut host = Host::default();
    for line in said.lines() {
        let Some((key, value)) = line.trim_end_matches('\r').split_once('=') else {
            continue;
        };
        let value = value.trim().to_owned();
        match key {
            "os" => host.os = value,
            "arch" => {
                host.arch = match value.as_str() {
                    "AMD64" => "x86_64".to_owned(),
                    "ARM64" => "arm64".to_owned(),
                    _ => value,
                }
            }
            "hv" => host.hv = value,
            "systemd" => host.systemd = value == "yes",
            "uid" => host.uid = value.parse().unwrap_or(u32::MAX),
            "user" => host.user = value,
            "sudo" => host.sudo = value == "yes",
            "glibc" => host.glibc = value,
            "home" => host.home = value,
            "release" => host.release = value,
            "programs" => host.programs = value,
            "adminkeys" => host.admin_keys = value == "yes",
            "elevated" => host.elevated = value == "yes",
            "shell" => host.shell = value,
            _ => {}
        }
    }
    host
}

fn check_host(host: &Host) -> Result<Platform> {
    let unsupported = || {
        coded(
            Code::NotSupported,
            format!(
                "enclo deploys to Linux x86-64, macOS arm64 and Windows x86-64, and this host is \
                 {} {}",
                host.os, host.arch
            ),
        )
    };
    let platform = host.platform().ok_or_else(unsupported)?;
    match platform {
        Platform::Linux => {
            if host.arch != "x86_64" {
                return Err(unsupported());
            }
            check_linux(host)?;
        }
        Platform::Mac => {
            if host.arch != "arm64" {
                return Err(coded(
                    Code::NotSupported,
                    format!(
                        "enclo runs on Apple silicon Macs, and this one is {}",
                        host.arch
                    ),
                ));
            }
            if host.hv != "1" {
                return Err(coded(
                    Code::NotSupported,
                    "this Mac has no Hypervisor.framework, so it cannot run a sandbox. A Mac \
                     inside a virtual machine needs nested virtualization",
                ));
            }
        }
        Platform::Windows => {
            if host.arch != "x86_64" {
                return Err(coded(
                    Code::NotSupported,
                    format!(
                        "enclo runs on Windows x86-64, and this host is {}. Windows on Arm has no \
                         release yet",
                        host.arch
                    ),
                ));
            }
            if host.hv != "usable" {
                return Err(coded(
                    Code::NotSupported,
                    "this host has no running Windows Hypervisor Platform, so it cannot run a \
                     sandbox. In an administrator's PowerShell there run \
                     `Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform`, \
                     then restart it",
                ));
            }
        }
    }
    Ok(platform)
}

fn check_linux(host: &Host) -> Result<()> {
    if host.hv == "missing" {
        return Err(coded(
            Code::NotSupported,
            "this host has no /dev/kvm, so it cannot run a sandbox. Enable virtualization in the \
             firmware, or nested virtualization if the host is a VM, or choose a provider and \
             plan that exposes KVM",
        ));
    }
    if !host.systemd {
        return Err(coded(
            Code::NotSupported,
            "this host does not run systemd, which enclo deploy installs the daemon under",
        ));
    }
    if !host.sudo {
        return Err(coded(
            Code::PolicyDenied,
            format!(
                "{} is not root and cannot sudo without a password, which installing needs once. \
                 Deploy as root, or as a user with passwordless sudo",
                host.user
            ),
        ));
    }
    let glibc: Vec<u32> = host
        .glibc
        .split('.')
        .filter_map(|p| p.parse().ok())
        .collect();
    if glibc.len() < 2 || (glibc[0], glibc[1]) < GLIBC_BASELINE {
        return Err(coded(
            Code::NotSupported,
            format!(
                "this host's glibc is {:?}, and enclo needs {}.{} or newer: Debian 12, Ubuntu \
                 22.04, RHEL 9 or later",
                host.glibc, GLIBC_BASELINE.0, GLIBC_BASELINE.1
            ),
        ));
    }
    Ok(())
}

/// The release of this client's version for `platform`, from the release
/// host.
fn download(home: &Home, platform: Platform) -> Result<PathBuf> {
    let version = env!("CARGO_PKG_VERSION");
    let name = format!(
        "enclo-{version}-{}.{}",
        platform.release(),
        platform.archive()
    );
    let url =
        format!("https://github.com/Nsttt/homebrew-enclo/releases/download/v{version}/{name}");
    let dir = home.root().join("cache");
    fs::create_dir_all(&dir)?;
    let dest = dir.join(&name);
    if dest.is_file() {
        return Ok(dest);
    }
    say(&format!("downloading {url}"));
    let part = dir.join(format!("{name}.part"));
    let status = Command::new("curl")
        .args(["-fsSL", "-o"])
        .arg(&part)
        .arg(&url)
        .status()
        .context("running curl")?;
    if !status.success() {
        let _ = fs::remove_file(&part);
        return Err(coded(
            Code::NotFound,
            format!(
                "there is no {} release of enclo {version} at {url}. Build one and pass it with \
                 --artifact",
                platform.describe()
            ),
        ));
    }
    fs::rename(&part, &dest)?;
    Ok(dest)
}

/// Checks every file of a release archive against its signed manifest, and
/// returns its version. The archive must be the release of `platform`. It
/// is unpacked into `dir`, which must not exist yet: a directory made new
/// for it, so nothing in it was put there by anyone else.
fn verify_artifact(artifact: &Path, dir: &Path, platform: Platform) -> Result<String> {
    crate::files::create_private_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    let result = (|| -> Result<String> {
        let is_zip = fs::File::open(artifact)
            .and_then(|mut f| {
                let mut magic = [0u8; 4];
                std::io::Read::read_exact(&mut f, &mut magic)?;
                Ok(magic == *b"PK\x03\x04")
            })
            .with_context(|| format!("reading {}", artifact.display()))?;
        if is_zip {
            crate::zip::unpack(artifact, dir)?;
        } else {
            let status = Command::new("tar")
                .arg("-xzf")
                .arg(artifact)
                .arg("-C")
                .arg(dir)
                .status()
                .context("running tar")?;
            if !status.success() {
                bail!("{} is not a release archive", artifact.display());
            }
        }
        let mut roots = fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.path());
        let root = roots
            .next()
            .ok_or_else(|| anyhow!("{} is empty", artifact.display()))?;
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if roots.next().is_some() || !name.starts_with("enclo-") {
            bail!(
                "{} is not an enclo release: it holds more than one enclo-<version>-<platform>",
                artifact.display()
            );
        }
        if !name.ends_with(&format!("-{}", platform.release())) {
            return Err(coded(
                Code::InvalidArgument,
                format!(
                    "{} holds {name}, and the host needs the {} release, \
                     enclo-<version>-{}.{}",
                    artifact.display(),
                    platform.describe(),
                    platform.release(),
                    platform.archive()
                ),
            ));
        }
        let manifest_path = root.join(enclo_release::install::MANIFEST);
        let text = fs::read(&manifest_path)
            .with_context(|| format!("{} has no signed manifest", artifact.display()))?;
        let signature = fs::read_to_string(root.join(enclo_release::install::SIGNATURE))
            .with_context(|| format!("{} has no manifest signature", artifact.display()))?;
        let manifest = enclo_release::Manifest::verify(&text, &signature)
            .map_err(|e| coded(Code::PolicyDenied, format!("{}: {e:#}", artifact.display())))?;
        for file in manifest.names() {
            manifest.check(file, &root.join(file))?;
        }
        let version = fs::read_to_string(root.join("VERSION"))?
            .lines()
            .next()
            .and_then(|l| l.trim_end_matches('\r').strip_prefix("enclo "))
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("{} names no version", artifact.display()))?;
        let expected = format!("enclo-{version}-{}", platform.release());
        if name != expected {
            bail!(
                "{} holds {name}, and its VERSION says {version}",
                artifact.display()
            );
        }
        Ok(version)
    })();
    let _ = fs::remove_dir_all(dir);
    result
}

/// The key for a host, made the first time: `~/.enclo/keys/<name>`.
fn ensure_key(home: &Home, name: &str) -> Result<PathBuf> {
    // A machine that never ran a sandbox has no home yet.
    let dir = home.root().join("keys");
    for dir in [home.root(), dir.as_path()] {
        crate::files::ensure_private_dir(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    let key = dir.join(name);
    if key.is_file() && key.with_extension("pub").is_file() {
        return Ok(key);
    }
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C"])
        .arg(format!("enclo-deploy:{name}"))
        .arg("-f")
        .arg(&key)
        .stdin(Stdio::null())
        .status()
        .context("running ssh-keygen")?;
    if !status.success() {
        bail!("ssh-keygen could not make {}", key.display());
    }
    Ok(key)
}

struct InstallVars {
    tarball: String,
    sha256: String,
    version: String,
    name: String,
    grantees: Vec<String>,
    login_user: String,
    pubkey: Option<String>,
}

/// The unit the daemon runs under.
fn unit() -> String {
    format!(
        "[Unit]
Description=enclo, microVM sandboxes for agent harnesses
Documentation=https://enclo.nstlopez.com
After=network-online.target
Wants=network-online.target

[Service]
User=enclo
Group=enclo
Environment=ENCLO_HOME={DATA}
ExecStart={BIN} daemon --system --home {DATA}
RuntimeDirectory=enclo
RuntimeDirectoryMode=0750
RuntimeDirectoryPreserve=yes
# Sandboxes outlive the daemon: a restart or an upgrade ends only it, and
# the next one adopts what runs.
KillMode=process
Delegate=yes
Restart=on-failure
RestartSec=2
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
"
    )
}

fn install_script(vars: &InstallVars) -> String {
    let q = |s: &str| shell_quote(s);
    let grantees = vars
        .grantees
        .iter()
        .map(|g| q(g))
        .collect::<Vec<_>>()
        .join(" ");
    let pubkey = vars
        .pubkey
        .as_deref()
        .map(q)
        .unwrap_or_else(|| "''".to_owned());
    format!(
        r#"set -eu
TARBALL={tarball}
SHA256={sha256}
VERSION={version}
NAME={name}
LOGIN_USER={login_user}
PUBKEY={pubkey}
say() {{ echo "    $*"; }}

got=$(sha256sum "$TARBALL" | cut -d' ' -f1)
if [ "$got" != "$SHA256" ]; then
    rm -f "$TARBALL"
    echo "the release arrived as $got, not $SHA256" >&2
    exit 1
fi

getent group enclo >/dev/null || groupadd --system enclo
if ! id enclo >/dev/null 2>&1; then
    useradd --system --gid enclo --home-dir {DATA} --no-create-home --shell /usr/sbin/nologin enclo
    say "made the enclo user"
fi
kvm_group=$(stat -c %G /dev/kvm)
usermod -aG "$kvm_group" enclo

mkdir -p {OPT}
stage={OPT}/.$VERSION.$$
rm -rf "$stage"
mkdir -p "$stage"
tar -xzf "$TARBALL" -C "$stage"
rm -f "$TARBALL"
tree=$(echo "$stage"/enclo-*)
[ -x "$tree/bin/enclo" ] || {{ echo "the release has no bin/enclo" >&2; exit 1; }}
chown -R root:root "$tree"
if [ -d {OPT}/"$VERSION" ]; then rm -rf {OPT}/"$VERSION".old && mv {OPT}/"$VERSION" {OPT}/"$VERSION".old; fi
mv "$tree" {OPT}/"$VERSION"
rm -rf "$stage" {OPT}/"$VERSION".old
ln -sfn {OPT}/"$VERSION"/bin/enclo {BIN}.new && mv -f {BIN}.new {BIN}
say "installed enclo $VERSION in {OPT}/$VERSION"

# Pulling an OCI image builds it with mkfs.erofs, which the release does
# not carry yet. The distribution's erofs-utils is the one to use, and a
# pull needs the network anyway.
if ! command -v mkfs.erofs >/dev/null 2>&1; then
    if command -v apt-get >/dev/null 2>&1; then
        DEBIAN_FRONTEND=noninteractive apt-get install -y -q erofs-utils >/dev/null 2>&1 || true
    elif command -v dnf >/dev/null 2>&1; then
        dnf install -y -q erofs-utils >/dev/null 2>&1 || true
    elif command -v zypper >/dev/null 2>&1; then
        zypper --non-interactive install erofs-utils >/dev/null 2>&1 || true
    fi
    if command -v mkfs.erofs >/dev/null 2>&1; then
        say "installed erofs-utils, which pulling an image needs"
        erofs_by_deploy=yes
    else
        say "could not install erofs-utils: sandboxes run, and pulling an OCI image will not until it is installed"
    fi
fi

install -d -o enclo -g enclo -m 0750 {DATA}
# So that --purge takes out only what deploy put in.
if [ "${{erofs_by_deploy:-}}" = yes ]; then touch {DATA}/.erofs-utils-by-deploy; fi
cat > {UNIT}.new <<'UNIT'
{unit}UNIT
mv {UNIT}.new {UNIT}
systemctl daemon-reload
systemctl enable --quiet enclod
systemctl restart enclod
for i in $(seq 1 100); do [ -S /run/enclo/enclod.sock ] && break; sleep 0.2; done
[ -S /run/enclo/enclod.sock ] || {{ journalctl -u enclod -n 20 --no-pager >&2; echo "enclod did not start" >&2; exit 1; }}
say "enclod runs: /run/enclo/enclod.sock"

for user in {grantees}; do
    usermod -aG enclo "$user"
    say "$user can use the daemon: it is in the enclo group"
done

if [ -n "$PUBKEY" ]; then
    home=$(getent passwd "$LOGIN_USER" | cut -d: -f6)
    group=$(id -gn "$LOGIN_USER")
    install -d -o "$LOGIN_USER" -g "$group" -m 0700 "$home/.ssh"
    keys="$home/.ssh/authorized_keys"
    touch "$keys"
    grep -v " enclo-deploy:$NAME\$" "$keys" > "$keys.enclo" || true
    echo "restrict,command=\"{BIN} dial-stdio\" $PUBKEY" >> "$keys.enclo"
    chown "$LOGIN_USER:$group" "$keys.enclo"
    chmod 600 "$keys.enclo"
    mv "$keys.enclo" "$keys"
    say "authorized a key for $LOGIN_USER that can only reach the daemon"
fi

if ! runuser -u enclo -- env HOME={DATA} ENCLO_HOME={DATA} {BIN} doctor > /tmp/enclo-doctor.$$ 2>&1; then
    sed 's/^/    /' /tmp/enclo-doctor.$$
    rm -f /tmp/enclo-doctor.$$
    echo "enclo doctor failed on the host" >&2
    exit 1
fi
sed 's/^/    doctor: /' /tmp/enclo-doctor.$$
rm -f /tmp/enclo-doctor.$$
"#,
        tarball = q(&vars.tarball),
        sha256 = q(&vars.sha256),
        version = q(&vars.version),
        name = q(&vars.name),
        login_user = q(&vars.login_user),
        unit = unit(),
    )
}

fn remove_script(name: &str, purge: bool) -> String {
    format!(
        r#"set -u
NAME={name}
say() {{ echo "    $*"; }}
systemctl disable --now enclod 2>/dev/null && say "stopped enclod"
rm -f {UNIT}
systemctl daemon-reload
# The socket's directory, which systemd keeps across restarts. Left behind,
# it would tell every client on this host that a system daemon is here.
rm -rf /run/enclo
case "$(readlink {BIN} 2>/dev/null)" in {OPT}/*) rm -f {BIN} ;; esac
rm -rf {OPT}
say "removed {OPT}, {BIN} and the unit"
for keys in /root/.ssh/authorized_keys /home/*/.ssh/authorized_keys; do
    [ -f "$keys" ] || continue
    if grep -q " enclo-deploy:$NAME\$" "$keys"; then
        grep -v " enclo-deploy:$NAME\$" "$keys" > "$keys.enclo"
        chown --reference="$keys" "$keys.enclo"; chmod 600 "$keys.enclo"; mv "$keys.enclo" "$keys"
        say "took the key for $NAME out of $keys"
    fi
done
if [ {purge} = yes ]; then
    pkill -u enclo 2>/dev/null; sleep 1; pkill -9 -u enclo 2>/dev/null
    if [ -e {DATA}/.erofs-utils-by-deploy ]; then
        if command -v apt-get >/dev/null 2>&1; then
            DEBIAN_FRONTEND=noninteractive apt-get remove -y -q erofs-utils >/dev/null 2>&1
        elif command -v dnf >/dev/null 2>&1; then
            dnf remove -y -q erofs-utils >/dev/null 2>&1
        elif command -v zypper >/dev/null 2>&1; then
            zypper --non-interactive remove erofs-utils >/dev/null 2>&1
        fi
        say "removed erofs-utils, which deploy had installed"
    fi
    rm -rf {DATA}
    userdel enclo 2>/dev/null
    groupdel enclo 2>/dev/null
    say "removed {DATA} and the enclo user and group"
fi
"#,
        name = shell_quote(name),
        purge = if purge { "yes" } else { "no" },
    )
}

/// `text` as one word for `sh`.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_context_is_named_after_its_host() {
        assert_eq!(default_name("root@box.example.com"), "box");
        assert_eq!(default_name("deploy@203.0.113.7"), "203.0.113.7");
        assert_eq!(default_name("myhost"), "myhost");
        assert_eq!(default_name("root@local"), "remote");
    }

    fn linux() -> Host {
        Host {
            os: "Linux".into(),
            arch: "x86_64".into(),
            hv: "usable".into(),
            systemd: true,
            uid: 0,
            sudo: true,
            user: "root".into(),
            glibc: "2.36".into(),
            home: "/root".into(),
            ..Host::default()
        }
    }

    fn mac() -> Host {
        Host {
            os: "Darwin".into(),
            arch: "arm64".into(),
            hv: "1".into(),
            uid: 501,
            user: "me".into(),
            home: "/Users/me".into(),
            release: "27.2".into(),
            ..Host::default()
        }
    }

    fn windows() -> Host {
        parse_host(
            "os=Windows\r\narch=AMD64\r\nhv=usable\r\nuser=me\r\nhome=C:\\Users\\me\r\n\
             programs=C:\\Users\\me\\AppData\\Local\\Programs\r\nadminkeys=yes\r\n\
             elevated=yes\r\nshell=cmd\r\nrelease=26300\r\n",
        )
    }

    #[test]
    fn a_host_is_checked_before_anything_is_sent() {
        assert_eq!(check_host(&linux()).unwrap(), Platform::Linux);
        let no_kvm = Host {
            hv: "missing".into(),
            ..linux()
        };
        assert!(format!("{:#}", check_host(&no_kvm).unwrap_err()).contains("/dev/kvm"));
        let old = Host {
            glibc: "2.31".into(),
            ..linux()
        };
        assert!(check_host(&old).is_err());
        let no_sudo = Host {
            uid: 1000,
            sudo: false,
            user: "me".into(),
            ..linux()
        };
        assert!(check_host(&no_sudo).is_err());
        let arm = Host {
            arch: "aarch64".into(),
            ..linux()
        };
        assert!(check_host(&arm).is_err());
        let bsd = Host {
            os: "FreeBSD".into(),
            ..linux()
        };
        assert!(format!("{:#}", check_host(&bsd).unwrap_err()).contains("FreeBSD"));
    }

    #[test]
    fn a_mac_needs_apple_silicon_and_its_hypervisor() {
        assert_eq!(check_host(&mac()).unwrap(), Platform::Mac);
        let intel = Host {
            arch: "x86_64".into(),
            ..mac()
        };
        assert!(format!("{:#}", check_host(&intel).unwrap_err()).contains("Apple silicon"));
        let no_hv = Host {
            hv: "0".into(),
            ..mac()
        };
        assert!(format!("{:#}", check_host(&no_hv).unwrap_err()).contains("Hypervisor"));
    }

    #[test]
    fn windows_is_read_from_its_probe_and_needs_the_hypervisor_platform() {
        let host = windows();
        assert_eq!(host.arch, "x86_64");
        assert!(host.admin_keys && host.elevated);
        assert_eq!(host.programs, "C:\\Users\\me\\AppData\\Local\\Programs");
        assert_eq!(check_host(&host).unwrap(), Platform::Windows);
        let off = Host {
            hv: "off".into(),
            ..windows()
        };
        assert!(format!("{:#}", check_host(&off).unwrap_err()).contains("HypervisorPlatform"));
        let arm = parse_host("os=Windows\narch=ARM64\nhv=usable\n");
        assert!(format!("{:#}", check_host(&arm).unwrap_err()).contains("Windows on Arm"));
    }

    #[test]
    fn each_platform_has_its_release_and_its_guest() {
        assert_eq!(Platform::Linux.release(), "linux-x86_64");
        assert_eq!(Platform::Mac.release(), "darwin-arm64");
        assert_eq!(Platform::Windows.release(), "windows-x86_64");
        assert_eq!(Platform::Windows.archive(), "zip");
        assert_eq!(Platform::Mac.guest_arch(), "aarch64");
        assert_eq!(Platform::Windows.guest_arch(), "x86_64");
    }

    #[test]
    fn the_dial_command_names_enclo_where_ssh_finds_it() {
        assert_eq!(linux().dial_command(Platform::Linux), None);
        assert_eq!(
            mac().dial_command(Platform::Mac).unwrap(),
            "'/Users/me/.local/bin/enclo' dial-stdio"
        );
        assert_eq!(
            windows().dial_command(Platform::Windows).unwrap(),
            "C:\\Users\\me\\AppData\\Local\\Programs\\enclo\\current\\bin\\enclo.exe dial-stdio"
        );
        assert_eq!(
            windows_command(
                "C:\\Users\\a b\\enclo.exe",
                "C:\\Windows\\system32\\cmd.exe"
            ),
            "\"C:\\Users\\a b\\enclo.exe\" dial-stdio"
        );
        assert_eq!(
            windows_command(
                "C:\\Users\\o'b\\enclo.exe",
                "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"
            ),
            "& 'C:\\Users\\o''b\\enclo.exe' dial-stdio"
        );
    }

    #[test]
    fn the_scripts_are_filled_in_and_quoted() {
        let script = fill(
            WINDOWS_INSTALL,
            &[
                ("VERSION", powershell_quote("1.2.3")),
                ("NAME", powershell_quote("box")),
                (
                    "PUBKEY",
                    powershell_quote("ssh-ed25519 AAA enclo-deploy:box"),
                ),
                ("UPLOAD", powershell_quote("enclo-1.zip")),
                ("SHA256", powershell_quote("ab")),
                ("ADMINKEYS", "$true".into()),
            ],
        );
        assert!(script.contains("$Version = '1.2.3'"));
        assert!(script.contains("$AdminKeys = $true"));
        assert!(!script.contains('@') || !script.contains("@VERSION@"));
        let script = fill(
            MAC_INSTALL,
            &[
                ("TARBALL", shell_quote("/tmp/x")),
                ("SHA256", shell_quote("ab")),
                ("VERSION", shell_quote("1.2.3")),
                ("NAME", shell_quote("it's")),
                ("PUBKEY", shell_quote("")),
            ],
        );
        assert!(script.contains(r"NAME='it'\''s'"));
        assert!(!script.contains("@NAME@"));
        assert_eq!(powershell_quote("o'b"), "'o''b'");
    }

    #[test]
    fn a_failure_is_told_by_its_last_lines_without_ssh_notices() {
        let said = last_lines(
            "** WARNING: connection is not using a post-quantum key exchange algorithm.\n\
             the release arrived as 00, not ff\n\
             #< CLIXML\n<Objs Version=\"1.1.0.1\"><Obj S=\"progress\"></Obj></Objs>\n",
            "    installed\n",
        );
        assert_eq!(said, "the release arrived as 00, not ff |     installed");
    }

    #[test]
    fn a_release_of_another_platform_is_refused() {
        let dir = std::env::temp_dir().join(format!("enclo-deploy-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("enclo-1.0.0-linux-x86_64")).unwrap();
        fs::write(
            dir.join("enclo-1.0.0-linux-x86_64/VERSION"),
            "enclo 1.0.0\n",
        )
        .unwrap();
        let archive = dir.join("a.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&dir)
            .arg("enclo-1.0.0-linux-x86_64")
            .status()
            .unwrap();
        assert!(status.success());
        let refused = verify_artifact(&archive, &dir.join("tree"), Platform::Windows).unwrap_err();
        assert!(
            format!("{refused:#}").contains("Windows x86-64 release"),
            "{refused:#}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_windows_scripts_are_small_and_plain() {
        // They travel as files, but each stays one tar block's worth of
        // small: nothing in them is data.
        for script in [WINDOWS_PROBE, WINDOWS_INSTALL, WINDOWS_REMOVE] {
            assert!(script.len() < 32 * 1024, "{} bytes", script.len());
            assert!(script.is_ascii(), "a Windows script holds a non-ASCII byte");
        }
    }

    #[test]
    fn the_windows_release_travels_as_a_tar_of_itself() {
        let dir = std::env::temp_dir().join(format!("enclo-deploy-tar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zip = dir.join("release.zip");
        let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&zip, &body).unwrap();
        let tar = wrap_in_tar(&zip, "enclo-1.2.3-42.zip", &dir).unwrap();
        let mut reader = enclo_tar::Reader::new(fs::File::open(&tar).unwrap());
        let entry = reader.next().unwrap().unwrap();
        assert_eq!(entry.path, b"enclo-1.2.3-42.zip");
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut reader.data(), &mut got).unwrap();
        assert_eq!(got, body);
        assert!(reader.next().unwrap().is_none());
        let _ = fs::remove_file(&tar);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(windows_arg("C:\\Users\\a b"), "\"C:\\Users\\a b\"");
    }

    #[test]
    fn quoting_survives_a_quote() {
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn the_unit_keeps_sandboxes_across_a_restart() {
        let unit = unit();
        assert!(unit.contains("KillMode=process"));
        assert!(unit.contains("User=enclo"));
        assert!(unit.contains("daemon --system --home /var/lib/enclo"));
    }

    #[test]
    fn the_linux_install_checks_what_arrived() {
        let script = install_script(&InstallVars {
            tarball: "/tmp/x.tar.gz".into(),
            sha256: "ab".into(),
            version: "1.2.3".into(),
            name: "box".into(),
            grantees: vec![],
            login_user: "root".into(),
            pubkey: None,
        });
        assert!(script.contains("SHA256='ab'"));
        assert!(script.contains("sha256sum \"$TARBALL\""));
    }
}
