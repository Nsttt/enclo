//! `enclo deploy <ssh-destination>`: installs enclo on a Linux host with
//! KVM, as a systemd service, and makes it a context of this machine.
//!
//! Everything goes over the user's own `ssh`, and the host needs no
//! outbound access. In order, each step stopping the deploy when it fails:
//!
//! 1. **Preflight**, read-only: Linux x86-64, `/dev/kvm`, systemd, root or
//!    sudo without a password, glibc 2.34 or newer.
//! 2. **The release.** The Linux tarball, `--artifact` or downloaded for
//!    this client's version, is checked here against its signed manifest
//!    with the key compiled into this binary, and only then sent.
//! 3. **Install**, as root: the `enclo` user and group, the release under
//!    `/opt/enclo/<version>`, `/usr/local/bin/enclo`, `/var/lib/enclo` for
//!    the daemon's sandboxes, and the `enclod` unit, restarted so an
//!    upgrade takes. `KillMode=process` leaves running sandboxes to the
//!    new daemon, which adopts them.
//! 4. **Access.** The login user, unless root, and each `--grant` join the
//!    `enclo` group. A key made for this host under `~/.enclo/keys/` goes
//!    into the login user's `authorized_keys` with `restrict` and a forced
//!    `enclo dial-stdio`, so it reaches the daemon and gets no shell.
//!    `--no-key` uses the user's own SSH identity instead.
//! 5. **Checks.** `enclo doctor` on the host, as the `enclo` user, then a
//!    sandbox through the new context that runs `uname -m`.
//!
//! Then the context is saved and made current, unless `--no-use`.
//! `--remove` takes it all off the host again, and `--purge` its data,
//! user, group and key line too. `--dry-run` runs the preflight and says
//! what the rest would do.
//!
//! Until the release carries its own `mkfs.erofs`, the install step adds
//! the distribution's erofs-utils when it is missing, so the host can pull
//! OCI images; that needs the host's package manager to reach its mirror.
//!
//! What it leaves out: `--fence`, the host firewall, which arrives with
//! Linux confinement; Linux arm64; and hosts without systemd.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use enclo_api::context::{Contexts, Remote};

use crate::error::{Code, coded};
use crate::home::Home;

/// The newest glibc a host may lack: what the Linux release is linked to.
const GLIBC_BASELINE: (u32, u32) = (2, 34);
/// Where the release goes on the host, and the daemon's home.
const OPT: &str = "/opt/enclo";
const DATA: &str = "/var/lib/enclo";
const BIN: &str = "/usr/local/bin/enclo";
const UNIT: &str = "/etc/systemd/system/enclod.service";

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

/// What the preflight found.
#[derive(Debug, Default)]
struct Host {
    os: String,
    arch: String,
    kvm: String,
    systemd: bool,
    uid: u32,
    sudo: bool,
    user: String,
    glibc: String,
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
    };

    step("preflight");
    let host = preflight(&ssh)?;
    say(&format!(
        "{} as {}: {} {}, glibc {}, /dev/kvm {}, systemd {}",
        options.destination,
        host.user,
        host.os,
        host.arch,
        host.glibc,
        host.kvm,
        if host.systemd { "yes" } else { "no" }
    ));
    check_host(&host)?;
    let root_prefix = if host.uid == 0 { "" } else { "sudo -n " };

    if options.remove {
        if options.dry_run {
            say(&format!(
                "would stop enclod, remove {UNIT}, {OPT} and {BIN}{}",
                if options.purge {
                    format!(", and {DATA}, the enclo user and group and the key line")
                } else {
                    String::new()
                }
            ));
            return Ok(0);
        }
        step("removing");
        let script = remove_script(&name, options.purge);
        ssh.run_script(&format!("{root_prefix}sh -s"), &script, None)?;
        let mut contexts = Contexts::load(home.root())?;
        if contexts.contexts.contains_key(&name) {
            let removed = contexts.remove(&name)?;
            contexts.save(home.root())?;
            if let Some(key) = removed.key.filter(|_| options.purge) {
                let _ = fs::remove_file(&key);
                let _ = fs::remove_file(key.with_extension("pub"));
            }
            say(&format!("removed the context {name}"));
        }
        say("done");
        return Ok(0);
    }

    step("the release");
    let artifact = match &options.artifact {
        Some(path) => path.clone(),
        None => download(&home)?,
    };
    let version = verify_artifact(&artifact)?;
    say(&format!(
        "{} is enclo {version}, and its signature is good",
        artifact.display()
    ));

    let key = if options.no_key {
        None
    } else {
        Some(ensure_key(&home, &name)?)
    };
    if options.dry_run {
        say(&format!(
            "would install enclo {version} in {OPT}/{version}, link {BIN}, run enclod from {UNIT} \
             as the enclo user with {DATA}, add {} to the enclo group{}, run enclo doctor there, \
             and save the context {name}{}",
            grantees(&host, &options.grants).join(", "),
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
    let upload = format!("/tmp/enclo-{version}-{}.tar.gz", std::process::id());
    ssh.run_script(
        &format!("umask 077 && cat > {}", shell_quote(&upload)),
        "",
        Some(&artifact),
    )?;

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
    let script = install_script(&InstallVars {
        tarball: upload,
        version: version.clone(),
        name: name.clone(),
        grantees: grantees(&host, &options.grants),
        login_user: host.user.clone(),
        pubkey,
    });
    ssh.run_script(&format!("{root_prefix}sh -s"), &script, None)?;

    step("saving the context");
    let mut contexts = Contexts::load(home.root())?;
    contexts.add(
        &name,
        Remote {
            ssh: options.destination.clone(),
            port: options.port,
            key: key.clone(),
            remote_command: None,
            arch: Some(host.arch.clone()),
        },
    )?;
    if !options.no_use {
        contexts.use_context(&name)?;
    }
    contexts.save(home.root())?;

    step("smoke test");
    let program = std::env::current_exe().context("finding this program")?;
    let (client, _) = enclo_api::connect::resolve(home.root(), &program, Some(&name))?;
    let node = client
        .node()
        .context("asking the deployed daemon for its node")?;
    say(&format!(
        "the daemon on {} is enclo {}, {} {}, {} vCPUs and {} MiB for sandboxes",
        options.destination,
        node.version,
        node.os,
        node.arch,
        node.capacity.cpus,
        node.capacity.memory_mib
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
    if printed != "x86_64" {
        bail!("the smoke test printed {printed:?}, not x86_64");
    }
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
    /// on its standard input, its output passed through. Fails with what
    /// it printed last when it fails.
    fn run_script(&self, remote: &str, script: &str, stdin_file: Option<&Path>) -> Result<String> {
        let mut child = self
            .command(remote)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting ssh")?;
        {
            let mut stdin = child.stdin.take().expect("stdin was piped");
            match stdin_file {
                Some(path) => {
                    let mut file = fs::File::open(path)
                        .with_context(|| format!("opening {}", path.display()))?;
                    std::io::copy(&mut file, &mut stdin).context("sending to the host")?;
                }
                None => stdin
                    .write_all(script.as_bytes())
                    .context("sending to the host")?,
            }
        }
        let output = child.wait_with_output()?;
        let out = String::from_utf8_lossy(&output.stdout).into_owned();
        let err = String::from_utf8_lossy(&output.stderr).into_owned();
        for line in out
            .lines()
            .filter(|l| l.starts_with("    ") || l.starts_with("enclo"))
        {
            eprintln!("{line}");
        }
        if !output.status.success() {
            let tail: Vec<&str> = err.lines().chain(out.lines()).rev().take(6).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            bail!(
                "{} on {} failed ({}): {}",
                remote.split_whitespace().next().unwrap_or(remote),
                self.destination,
                output.status,
                tail.join(" | ")
            );
        }
        Ok(out)
    }
}

fn preflight(ssh: &Ssh) -> Result<Host> {
    let script = r#"
echo "os=$(uname -s)"
echo "arch=$(uname -m)"
if [ ! -e /dev/kvm ]; then echo "kvm=missing"
elif [ -r /dev/kvm ] && [ -w /dev/kvm ]; then echo "kvm=usable"
else echo "kvm=present"; fi
if [ -d /run/systemd/system ]; then echo "systemd=yes"; else echo "systemd=no"; fi
echo "uid=$(id -u)"
echo "user=$(id -un)"
if [ "$(id -u)" = 0 ] || sudo -n true 2>/dev/null; then echo "sudo=yes"; else echo "sudo=no"; fi
echo "glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')"
"#;
    let out = ssh.run_script("sh -s", script, None).map_err(|e| {
        coded(
            Code::Unavailable,
            format!(
                "{e:#}. Check that `ssh {}` logs in without a prompt",
                ssh.destination
            ),
        )
    })?;
    let mut host = Host::default();
    for line in out.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().to_owned();
        match key {
            "os" => host.os = value,
            "arch" => host.arch = value,
            "kvm" => host.kvm = value,
            "systemd" => host.systemd = value == "yes",
            "uid" => host.uid = value.parse().unwrap_or(u32::MAX),
            "user" => host.user = value,
            "sudo" => host.sudo = value == "yes",
            "glibc" => host.glibc = value,
            _ => {}
        }
    }
    Ok(host)
}

fn check_host(host: &Host) -> Result<()> {
    if host.os != "Linux" || host.arch != "x86_64" {
        return Err(coded(
            Code::NotSupported,
            format!(
                "enclo deploys to Linux x86-64, and this host is {} {}",
                host.os, host.arch
            ),
        ));
    }
    if host.kvm == "missing" {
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

/// The Linux release of this client's version, from the release host.
fn download(home: &Home) -> Result<PathBuf> {
    let version = env!("CARGO_PKG_VERSION");
    let name = format!("enclo-{version}-linux-x86_64.tar.gz");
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
                "there is no Linux release of enclo {version} at {url}. Build one with \
                 scripts/release.sh on a Linux x86-64 machine and pass it with --artifact"
            ),
        ));
    }
    fs::rename(&part, &dest)?;
    Ok(dest)
}

/// Checks every file of a release tarball against its signed manifest, and
/// returns its version.
fn verify_artifact(artifact: &Path) -> Result<String> {
    let dir = std::env::temp_dir().join(format!("enclo-deploy-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let result = (|| -> Result<String> {
        let status = Command::new("tar")
            .arg("-xzf")
            .arg(artifact)
            .arg("-C")
            .arg(&dir)
            .status()
            .context("running tar")?;
        if !status.success() {
            bail!("{} is not a release tarball", artifact.display());
        }
        let mut roots = fs::read_dir(&dir)?.filter_map(|e| e.ok()).map(|e| e.path());
        let root = roots
            .next()
            .ok_or_else(|| anyhow!("{} is empty", artifact.display()))?;
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !name.ends_with("-linux-x86_64") || roots.next().is_some() {
            bail!(
                "{} is not a Linux x86-64 release: it holds {name}",
                artifact.display()
            );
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
            .and_then(|l| l.strip_prefix("enclo "))
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("{} names no version", artifact.display()))?;
        Ok(version)
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

/// The key for a host, made the first time: `~/.enclo/keys/<name>`.
fn ensure_key(home: &Home, name: &str) -> Result<PathBuf> {
    let dir = home.root().join("keys");
    crate::files::ensure_private_dir(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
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
VERSION={version}
NAME={name}
LOGIN_USER={login_user}
PUBKEY={pubkey}
say() {{ echo "    $*"; }}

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

    #[test]
    fn a_host_is_checked_before_anything_is_sent() {
        let good = Host {
            os: "Linux".into(),
            arch: "x86_64".into(),
            kvm: "usable".into(),
            systemd: true,
            uid: 0,
            sudo: true,
            user: "root".into(),
            glibc: "2.36".into(),
        };
        assert!(check_host(&good).is_ok());
        let no_kvm = Host {
            kvm: "missing".into(),
            ..Host {
                ..good_clone(&good)
            }
        };
        assert!(format!("{:#}", check_host(&no_kvm).unwrap_err()).contains("/dev/kvm"));
        let old = Host {
            glibc: "2.31".into(),
            ..good_clone(&good)
        };
        assert!(check_host(&old).is_err());
        let mac = Host {
            os: "Darwin".into(),
            arch: "arm64".into(),
            ..good_clone(&good)
        };
        assert!(check_host(&mac).is_err());
        let no_sudo = Host {
            uid: 1000,
            sudo: false,
            user: "me".into(),
            ..good_clone(&good)
        };
        assert!(check_host(&no_sudo).is_err());
    }

    fn good_clone(host: &Host) -> Host {
        Host {
            os: host.os.clone(),
            arch: host.arch.clone(),
            kvm: host.kvm.clone(),
            systemd: host.systemd,
            uid: host.uid,
            sudo: host.sudo,
            user: host.user.clone(),
            glibc: host.glibc.clone(),
        }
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
}
