//! The spec file: what one boot of the shim starts, and what it does then.
//!
//! A spec with a `serve` table is for `enclo-shim serve`: it names the
//! sandbox's lock, its exec directories and its timeouts, and no commands,
//! since those come over the control socket. A spec without one is for
//! `enclo-shim run`, which runs the spec's own `exec` list and stops. The
//! hand-written specs of the tests and benchmarks are of that kind.
//!
//! Every field added since the first spec is optional, so a spec from
//! before it existed means what it always did.

use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use enclo_net::{Floor, Policy};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    #[serde(default = "default_vcpus")]
    pub vcpus: u8,
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u32,
    /// Read-only EROFS image holding the agent. Becomes `/dev/vda`.
    pub system_image: PathBuf,
    /// Read-only root image. Becomes `/dev/vdb`.
    pub root_image: PathBuf,
    /// Writable ext4 disk, overlaid on the root image. Becomes `/dev/vdc`.
    pub writable_disk: PathBuf,
    /// Directory for the agent socket, console log, and report. Created if
    /// missing.
    #[serde(default = "default_run_dir")]
    pub run_dir: PathBuf,
    #[serde(default = "default_hostname")]
    pub hostname: String,
    /// Absent, or a network whose policy is `none`, means the guest gets no
    /// network device.
    pub network: Option<NetworkSpec>,
    /// Commands to run in order once the guest is ready.
    #[serde(default)]
    pub exec: Vec<ExecSpec>,
    /// How long to wait for the agent to report ready. Absent means the
    /// supervisor's own deadline, which is 30 seconds.
    pub boot_timeout_secs: Option<u64>,
    /// The most bytes kept from each of a command's two output streams.
    /// Past it the shim stops writing and keeps counting, and the report
    /// says the stream was cut. Absent means no limit.
    pub output_limit_bytes: Option<u64>,
    /// Stop at the first command that does not exit with status zero, and
    /// report the ones after it as never run. Off by default: the commands
    /// of a hand-written spec are independent probes.
    #[serde(default)]
    pub stop_on_failure: bool,
    /// Present for `enclo-shim serve`, which keeps the VM up and takes its
    /// commands over the control socket. A spec with it names no `exec`.
    pub serve: Option<ServeSpec>,
}

/// What a supervisor that stays up needs to know about its sandbox.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServeSpec {
    /// The sandbox's id, which every record names.
    pub sandbox: String,
    /// Where each exec gets a numbered directory.
    pub execs_dir: PathBuf,
    /// The sandbox's lock. The supervisor holds it for as long as it runs.
    pub lock_file: PathBuf,
    /// An empty file whose modification time is the last use.
    pub used_file: PathBuf,
    /// How long the VM stays up with nothing running. Zero means for ever.
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// When the sandbox's time to live runs out, in Unix seconds of the
    /// wall clock. The VM is stopped then, with the reason `expired`.
    #[serde(default)]
    pub expires_at_unix: Option<u64>,
    /// The most execs and streams that run at once.
    #[serde(default = "default_max_execs")]
    pub max_execs: usize,
    /// How many finished exec directories are kept.
    #[serde(default = "default_keep_execs")]
    pub keep_execs: usize,
    /// Between SIGTERM and SIGKILL for a command whose time is up.
    #[serde(default = "default_kill_grace_ms")]
    pub kill_grace_ms: u64,
    /// The free space on the host volume below which no exec starts. Half
    /// of it shuts the VM down.
    #[serde(default = "default_min_free_bytes")]
    pub min_free_bytes: u64,
}

fn default_idle_timeout_secs() -> u64 {
    900
}

fn default_max_execs() -> usize {
    32
}

fn default_keep_execs() -> usize {
    20
}

fn default_kill_grace_ms() -> u64 {
    5000
}

fn default_min_free_bytes() -> u64 {
    64 << 20
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkSpec {
    /// The guest's address. The range exists only inside the shim.
    pub address: Ipv4Addr,
    pub prefix_len: u8,
    /// The shim's address inside that range: the guest's gateway and resolver.
    pub gateway: Ipv4Addr,
    /// Resolvers the shim forwards the guest's DNS queries to. Absent means
    /// the fixed public ones.
    #[serde(default = "default_dns_upstream")]
    pub dns_upstream: Vec<Ipv4Addr>,
    /// Whether the system's resolvers are asked when none of
    /// `dns_upstream` answers. On by default, for a per-user daemon on a
    /// network that blocks outside resolvers.
    #[serde(default = "default_dns_fallback")]
    pub dns_fallback: bool,
    /// `none`, `public` or `open`. `public` keeps the guest off loopback and
    /// private ranges, `open` allows the private ranges the floor allows,
    /// and `none` gives the guest no network device. Whoever writes the spec
    /// has already decided the sandbox may have it: see `Policy::admit`.
    /// Specs from before the three policies call it `egress`.
    #[serde(default, alias = "egress", with = "policy_name")]
    pub policy: Policy,
    /// Ranges no destination may be in, whatever the policy: `host`, an
    /// address, or an address with a prefix length. Absent means the
    /// default floor, `host` and the metadata range. Checked when the spec
    /// is read.
    pub floor: Option<Vec<String>>,
}

impl NetworkSpec {
    /// The floor the spec names, or the default one.
    pub fn floor(&self) -> Result<Floor> {
        match &self.floor {
            None => Ok(Floor::default()),
            Some(entries) => {
                Floor::parse(entries).map_err(|why| anyhow::anyhow!("network.floor: {why}"))
            }
        }
    }
}

fn default_dns_upstream() -> Vec<Ipv4Addr> {
    enclo_net::dns::DEFAULT_UPSTREAMS.to_vec()
}

fn default_dns_fallback() -> bool {
    true
}

/// A [`Policy`] in the spec, by its name.
mod policy_name {
    use enclo_net::Policy;
    use serde::{Deserialize, Deserializer, de::Error};

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Policy, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecSpec {
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default = "default_exec_timeout_secs")]
    pub timeout_secs: u64,
    /// Where this command's stdout goes. Absent means the shim's own stdout.
    /// The file is created with mode 0600 if it is missing and appended to
    /// if it is not, so several commands can share one file.
    pub stdout_file: Option<PathBuf>,
    /// The same for stderr.
    pub stderr_file: Option<PathBuf>,
}

fn default_vcpus() -> u8 {
    2
}

fn default_memory_mib() -> u32 {
    1024
}

fn default_run_dir() -> PathBuf {
    PathBuf::from("run")
}

fn default_hostname() -> String {
    "enclo".to_owned()
}

fn default_exec_timeout_secs() -> u64 {
    120
}

impl Spec {
    /// Reads a spec and resolves its paths against the file's own directory,
    /// so a spec works the same from any working directory.
    pub fn load(path: &Path) -> Result<Spec> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut spec: Spec =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;

        let base = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let base = base
            .canonicalize()
            .with_context(|| format!("resolving {}", base.display()))?;
        for image in [
            &mut spec.system_image,
            &mut spec.root_image,
            &mut spec.writable_disk,
        ] {
            let joined = base.join(&*image);
            *image = joined
                .canonicalize()
                .with_context(|| format!("disk image {}", joined.display()))?;
        }
        spec.run_dir = base.join(&spec.run_dir);
        // The VM process works from inside the run directory, so a relative
        // output file has to be pinned to the spec's directory here.
        for exec in &mut spec.exec {
            for file in [&mut exec.stdout_file, &mut exec.stderr_file]
                .into_iter()
                .flatten()
            {
                *file = base.join(&*file);
            }
        }
        if let Some(serve) = &mut spec.serve {
            for file in [
                &mut serve.execs_dir,
                &mut serve.lock_file,
                &mut serve.used_file,
            ] {
                *file = base.join(&*file);
            }
        }

        spec.validate()?;
        // The device is the network: without one there is nothing to stop.
        if spec.network.as_ref().map(|net| net.policy) == Some(Policy::None) {
            spec.network = None;
        }
        Ok(spec)
    }

    fn validate(&self) -> Result<()> {
        if self.vcpus == 0 {
            bail!("vcpus must be at least 1");
        }
        if self.memory_mib < 64 {
            bail!("memory_mib must be at least 64");
        }
        if self.hostname.is_empty() || self.hostname.len() > 63 {
            bail!("hostname must be 1 to 63 bytes");
        }
        if let Some(serve) = &self.serve {
            if !self.exec.is_empty() {
                bail!("a spec with a serve table runs no exec of its own");
            }
            if serve.sandbox.is_empty() {
                bail!("serve.sandbox names no sandbox");
            }
            if serve.max_execs == 0 {
                bail!("serve.max_execs must be at least 1");
            }
        }
        for (index, exec) in self.exec.iter().enumerate() {
            if exec.argv.is_empty() {
                bail!("exec[{index}] has an empty argv");
            }
        }
        if let Some(net) = &self.network {
            if net.prefix_len == 0 || net.prefix_len > 30 {
                bail!("network.prefix_len must be between 1 and 30");
            }
            let mask = u32::MAX << (32 - net.prefix_len);
            let (address, gateway) = (u32::from(net.address), u32::from(net.gateway));
            if address == gateway {
                bail!("network.address and network.gateway must differ");
            }
            if address & mask != gateway & mask {
                bail!(
                    "network.gateway is outside network.address/{}",
                    net.prefix_len
                );
            }
            if net.dns_upstream.is_empty() {
                bail!("network.dns_upstream needs at least one resolver");
            }
            net.floor()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory with three empty image files and a spec that names them.
    struct Fixture {
        dir: PathBuf,
    }

    impl Fixture {
        fn new(name: &str, extra: &str) -> Fixture {
            let dir =
                std::env::temp_dir().join(format!("enclo-spec-test-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("images")).unwrap();
            for image in ["system.erofs", "rootfs.erofs", "upper.ext4"] {
                fs::write(dir.join("images").join(image), b"").unwrap();
            }
            let spec = format!(
                r#"{{
                    "system_image": "images/system.erofs",
                    "root_image": "images/rootfs.erofs",
                    "writable_disk": "images/upper.ext4"
                    {extra}
                }}"#
            );
            fs::write(dir.join("spec.json"), spec).unwrap();
            Fixture { dir }
        }

        fn load(&self) -> Result<Spec> {
            Spec::load(&self.dir.join("spec.json"))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn network(fields: &str) -> String {
        format!(r#", "network": {{ {fields} }}"#)
    }

    const GOOD_NETWORK: &str = r#""address": "10.60.0.2", "prefix_len": 24,
        "gateway": "10.60.0.1", "dns_upstream": ["1.1.1.1"]"#;

    #[test]
    fn paths_resolve_against_the_spec_file_not_the_working_directory() {
        let fixture = Fixture::new("paths", "");
        let spec = fixture.load().unwrap();
        let base = fixture.dir.canonicalize().unwrap();
        assert_eq!(spec.system_image, base.join("images/system.erofs"));
        assert_eq!(spec.writable_disk, base.join("images/upper.ext4"));
        assert_eq!(spec.run_dir, base.join("run"));
    }

    #[test]
    fn defaults_are_filled_in() {
        let spec = Fixture::new("defaults", "").load().unwrap();
        assert_eq!((spec.vcpus, spec.memory_mib), (2, 1024));
        assert_eq!(spec.hostname, "enclo");
        assert!(spec.network.is_none());
        assert!(spec.exec.is_empty());
    }

    #[test]
    fn a_missing_image_is_named_in_the_error() {
        let fixture = Fixture::new("missing", "");
        fs::remove_file(fixture.dir.join("images/rootfs.erofs")).unwrap();
        let err = format!("{:#}", fixture.load().unwrap_err());
        assert!(err.contains("rootfs.erofs"), "{err}");
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let err = Fixture::new("unknown", r#", "memory": 512"#)
            .load()
            .unwrap_err();
        assert!(format!("{err:#}").contains("unknown field"), "{err:#}");
    }

    #[test]
    fn network_defaults_to_the_public_policy_and_the_default_floor() {
        let spec = Fixture::new("egress", &network(GOOD_NETWORK))
            .load()
            .unwrap();
        let net = spec.network.unwrap();
        assert_eq!(net.policy, Policy::Public);
        assert_eq!(net.floor().unwrap(), Floor::default());
        assert!(net.dns_fallback);

        let open = format!(r#"{GOOD_NETWORK}, "policy": "open""#);
        let spec = Fixture::new("policy-open", &network(&open)).load().unwrap();
        assert_eq!(spec.network.unwrap().policy, Policy::Open);
    }

    #[test]
    fn a_spec_from_before_the_policies_still_says_egress() {
        let open = format!(r#"{GOOD_NETWORK}, "egress": "open""#);
        let spec = Fixture::new("egress-open", &network(&open)).load().unwrap();
        assert_eq!(spec.network.unwrap().policy, Policy::Open);
    }

    #[test]
    fn the_policy_none_means_no_network_device() {
        let none = format!(r#"{GOOD_NETWORK}, "policy": "none""#);
        let spec = Fixture::new("policy-none", &network(&none)).load().unwrap();
        assert!(spec.network.is_none());
        let err = Fixture::new(
            "policy-bad",
            &network(&format!(r#"{GOOD_NETWORK}, "policy": "private""#)),
        )
        .load()
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("none, public and open"),
            "{err:#}"
        );
    }

    #[test]
    fn a_network_needs_only_its_addresses() {
        let fields = r#""address": "10.60.0.2", "prefix_len": 24, "gateway": "10.60.0.1""#;
        let net = Fixture::new("minimal", &network(fields))
            .load()
            .unwrap()
            .network
            .unwrap();
        assert_eq!(net.dns_upstream, enclo_net::dns::DEFAULT_UPSTREAMS.to_vec());
    }

    #[test]
    fn a_floor_is_checked_when_the_spec_is_read() {
        let floor = format!(r#"{GOOD_NETWORK}, "floor": ["host", "10.50.0.0/16"]"#);
        let net = Fixture::new("floor", &network(&floor))
            .load()
            .unwrap()
            .network
            .unwrap();
        assert_eq!(
            net.floor().unwrap(),
            Floor::parse(&["host", "10.50.0.0/16"]).unwrap()
        );
        let bad = format!(r#"{GOOD_NETWORK}, "floor": ["10.50.0.0/40"]"#);
        let err = Fixture::new("floor-bad", &network(&bad))
            .load()
            .unwrap_err();
        assert!(format!("{err:#}").contains("network.floor"), "{err:#}");
    }

    #[test]
    fn a_gateway_outside_the_guest_network_is_rejected() {
        let fields = r#""address": "10.60.0.2", "prefix_len": 24,
            "gateway": "10.60.1.1", "dns_upstream": ["1.1.1.1"]"#;
        let err = Fixture::new("gateway", &network(fields))
            .load()
            .unwrap_err();
        assert!(format!("{err:#}").contains("outside"), "{err:#}");
    }

    #[test]
    fn a_network_without_a_resolver_is_rejected() {
        let fields = r#""address": "10.60.0.2", "prefix_len": 24,
            "gateway": "10.60.0.1", "dns_upstream": []"#;
        let err = Fixture::new("resolver", &network(fields))
            .load()
            .unwrap_err();
        assert!(format!("{err:#}").contains("resolver"), "{err:#}");
    }

    #[test]
    fn output_files_resolve_against_the_spec_file() {
        let extra = &r#", "output_limit_bytes": 4096, "stop_on_failure": true, "exec": [
            { "argv": ["true"], "stdout_file": "out/stdout", "stderr_file": "ABS_STDERR" },
            { "argv": ["true"] }
        ]"#
        .replace(r#""ABS_STDERR""#, &json_abs("stderr"));
        let fixture = Fixture::new("output", extra);
        let spec = fixture.load().unwrap();
        let base = fixture.dir.canonicalize().unwrap();
        assert_eq!(spec.output_limit_bytes, Some(4096));
        assert!(spec.stop_on_failure);
        assert_eq!(spec.exec[0].stdout_file, Some(base.join("out/stdout")));
        assert_eq!(spec.exec[0].stderr_file, Some(PathBuf::from(abs("stderr"))));
        assert_eq!(spec.exec[1].stdout_file, None);
    }

    #[test]
    fn a_spec_without_the_new_fields_keeps_the_old_behaviour() {
        let spec = Fixture::new("old", r#", "exec": [{ "argv": ["true"] }]"#)
            .load()
            .unwrap();
        assert_eq!(spec.output_limit_bytes, None);
        assert!(!spec.stop_on_failure);
        assert!(spec.exec[0].stdout_file.is_none() && spec.exec[0].stderr_file.is_none());
    }

    /// A path that is absolute on this host, and the same in JSON.
    fn abs(name: &str) -> String {
        if cfg!(windows) {
            format!(r"C:\abs\{name}")
        } else {
            format!("/abs/{name}")
        }
    }

    fn json_abs(name: &str) -> String {
        serde_json::to_string(&abs(name)).unwrap()
    }

    #[allow(non_snake_case)]
    fn SERVE() -> String {
        format!(
            r#", "serve": {{ "sandbox": "sb_k3m9x2pq", "execs_dir": "execs",
        "lock_file": {}, "used_file": "used" }}"#,
            json_abs("lock")
        )
    }

    #[test]
    fn a_serve_table_fills_in_its_defaults_and_resolves_its_paths() {
        let fixture = Fixture::new("serve", &SERVE());
        let spec = fixture.load().unwrap();
        let base = fixture.dir.canonicalize().unwrap();
        let serve = spec.serve.unwrap();
        assert_eq!(serve.sandbox, "sb_k3m9x2pq");
        assert_eq!(serve.execs_dir, base.join("execs"));
        assert_eq!(serve.lock_file, PathBuf::from(abs("lock")));
        assert_eq!(serve.used_file, base.join("used"));
        assert_eq!(
            (serve.idle_timeout_secs, serve.max_execs, serve.keep_execs),
            (900, 32, 20)
        );
        assert_eq!(
            (serve.kill_grace_ms, serve.min_free_bytes),
            (5000, 64 << 20)
        );
        assert!(Fixture::new("noserve", "").load().unwrap().serve.is_none());
    }

    #[test]
    fn a_serve_spec_runs_no_exec_of_its_own() {
        let extra = format!(r#"{}, "exec": [{{ "argv": ["true"] }}]"#, SERVE());
        let err = Fixture::new("serve-exec", &extra).load().unwrap_err();
        assert!(format!("{err:#}").contains("no exec"), "{err:#}");
        let extra = SERVE().replace(r#""used" }"#, r#""used", "idle": 3 }"#);
        let err = Fixture::new("serve-unknown", &extra).load().unwrap_err();
        assert!(format!("{err:#}").contains("unknown field"), "{err:#}");
    }

    #[test]
    fn an_exec_needs_a_command() {
        let err = Fixture::new("exec", r#", "exec": [{ "argv": [] }]"#)
            .load()
            .unwrap_err();
        assert!(format!("{err:#}").contains("empty argv"), "{err:#}");
    }
}
