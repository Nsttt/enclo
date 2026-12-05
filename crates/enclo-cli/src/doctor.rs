//! `enclo doctor`: can this machine run a sandbox, and if not, what to do.
//!
//! Five checks, in the order they depend on each other:
//!
//! 1. the shim and the guest images are where the dist says they are, and
//!    the root image a release pins is downloaded, if it is not yet,
//! 2. the hypervisor will let the shim create a VM: on macOS the shim must
//!    carry the hypervisor entitlement, on Linux `/dev/kvm` must open, and
//!    on Windows the Windows Hypervisor Platform must be enabled and its
//!    hypervisor running,
//! 3. a throwaway sandbox boots and runs `echo ok`,
//! 4. it shuts down cleanly, with its disk unmounted,
//! 5. what confined its VM process, and whether that process ran the
//!    libraries bundled with a release. The VM process writes this down in
//!    its run directory. Nothing confining it is reported as a fact and is
//!    no failure, since the user can do nothing about it. A release shim
//!    that ran a libkrun from elsewhere is a failure.
//!
//! Each check is one line, and a failure names the fix. `enclo setup` runs
//! the same checks before it registers anything, which is why they are a
//! function that returns its findings and not only something that prints.
//!
//! A check that passed may add one line of advice. The boot check does when
//! the boot was slow, which is what a host that is itself a virtual machine
//! looks like. Only the first command after a sandbox was stopped pays for
//! a boot, but that one is felt, so it is worth saying how to make it
//! cheaper.
//!
//! After them comes one line that cannot fail: which resolver a sandbox's
//! DNS goes to, the fixed public ones or, where they do not answer, the
//! system's. A sandbox with no route to the internet still boots, and
//! whether one is wanted is not for this to say, so no network check fails.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};

use crate::exec::{self, CommandSpec, Offsets, Request};
use crate::home::{Dist, Home};
use crate::id::SandboxId;
use crate::store::{self, CreateOptions};
use crate::vm::{self, Stopped};

/// How long the boot check gives the one command it runs.
const BOOT_COMMAND_TIMEOUT_SECS: u64 = 30;

/// A boot that takes longer than this is called slow. On hardware that runs
/// the guest directly a boot takes a few hundred milliseconds.
const SLOW_BOOT_MS: f64 = 2000.0;
/// The memory the advice for a slow host names. Measured on a Linux arm64
/// guest of a Mac, a sandbox booted in under a second up to this size and in
/// seven seconds and more above it.
const FAST_BOOT_MEMORY_MIB: u32 = 1024;

/// The entitlement macOS wants on a binary that creates a VM.
#[cfg(target_os = "macos")]
const HYPERVISOR_ENTITLEMENT: &str = "com.apple.security.hypervisor";

/// The outcome of one check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    /// What was found, or what is wrong and how to fix it. One line.
    pub detail: String,
    /// Advice that goes with a check that passed. One line.
    pub note: Option<String>,
}

impl Check {
    fn new(name: &'static str, outcome: Result<String>) -> Check {
        let (ok, detail) = match outcome {
            Ok(detail) => (true, detail),
            Err(err) => (false, format!("{err:#}")),
        };
        Check {
            name,
            ok,
            detail: one_line(&detail),
            note: None,
        }
    }

    /// The line `enclo doctor` prints for this check.
    pub fn line(&self) -> String {
        let mark = if self.ok { "ok   " } else { "FAIL " };
        format!("{mark} {}: {}", self.name, self.detail)
    }

    /// The line that follows it when the check has advice to give. It
    /// starts with its own mark, so counting the `ok` lines still counts
    /// the checks.
    pub fn note_line(&self) -> Option<String> {
        let note = self.note.as_ref()?;
        Some(format!("note  {}: {note}", self.name))
    }
}

/// Folds a message onto one line. Errors here can carry the end of a log.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Runs every check, handing each to `report` as soon as it is known, and
/// returns whether all of them passed. A check that cannot run because an
/// earlier one failed is skipped, not reported as a second failure.
pub fn run(home: &Home, report: &mut dyn FnMut(&Check)) -> bool {
    let dist = Dist::find(home);
    let files = Check::new(
        "runtime files",
        dist.as_ref()
            .map(|dist| {
                // An install keeps them side by side. A source tree does not.
                let images = dist.root_image.parent().unwrap_or(&dist.root_image);
                format!(
                    "the shim is {} and the guest images are in {}",
                    dist.shim.display(),
                    images.display()
                )
            })
            .map_err(|err| anyhow::anyhow!("{err:#}")),
    );
    report(&files);
    let Ok(dist) = dist else {
        return false;
    };

    let hypervisor = Check::new("hypervisor", hypervisor(&dist));
    report(&hypervisor);
    if !hypervisor.ok {
        return false;
    }

    let image = Check::new("sandbox image", sandbox_image(&dist));
    report(&image);
    if !image.ok {
        return false;
    }

    let (booted, stopped, confined) = boot(home, &dist);
    let note = booted.as_ref().ok().and_then(Booted::slow_note);
    let mut boot = Check::new("boot", booted.map(|booted| booted.detail()));
    boot.note = note;
    report(&boot);
    let Some(stopped) = stopped else {
        return false;
    };
    let shutdown = Check::new("shutdown", stopped.and_then(shutdown_detail));
    report(&shutdown);
    let confinement = Check::new(
        "confinement",
        confinement_detail(confined.as_deref(), &dist),
    );
    report(&confinement);
    report(&dns());
    boot.ok && shutdown.ok && confinement.ok
}

/// What `confinement.json` from a sandbox that booted says, in one line.
fn confinement_detail(record: Option<&[u8]>, dist: &Dist) -> Result<String> {
    let Some(record) = record else {
        return Ok(
            "the shim did not say what confines its VM process, so it predates the \
                   Seatbelt profile and nothing does. A guest that escapes the VM lands in \
                   this user's account"
                .to_owned(),
        );
    };
    let record: serde_json::Value = serde_json::from_slice(record)
        .map_err(|err| anyhow::anyhow!("the shim's confinement record does not parse: {err}"))?;
    // A release keeps its own libkrun in `lib` beside `libexec`, and the
    // shim must have run that one.
    // A Windows release keeps them beside the shim, where Windows looks.
    let bundled = dist
        .shim
        .parent()
        .filter(|dir| dir.file_name().is_some_and(|name| name == "libexec"))
        .and_then(|libexec| {
            if cfg!(windows) {
                Some(libexec.to_path_buf()).filter(|dir| dir.join("krun.dll").is_file())
            } else {
                libexec
                    .parent()
                    .map(|root| root.join("lib"))
                    .filter(|lib| lib.join("libkrun.2.dylib").is_file())
            }
        })
        .and_then(|lib| lib.canonicalize().ok());
    let libkrun = record["libkrun"].as_str().map(Path::new);
    // Compared canonical on both sides: on Windows the bundled directory
    // canonicalizes to a `\\?\C:\...` path, and the shim reports a plain one.
    let libkrun_real = libkrun.map(|path| path.canonicalize().unwrap_or_else(|_| path.to_owned()));
    if let (Some(lib), Some(libkrun), Some(real)) = (&bundled, libkrun, &libkrun_real)
        && !real.starts_with(lib)
    {
        bail!(
            "the shim ran {} and not the libkrun bundled in {}. Install enclo again",
            libkrun.display(),
            lib.display()
        );
    }
    let libraries = match (&bundled, libkrun) {
        (Some(_), _) => " It ran the libkrun and libkrunfw bundled with this release.".to_owned(),
        (None, Some(libkrun)) => format!(" It ran libkrun from {}.", libkrun.display()),
        (None, None) => String::new(),
    };
    match record["confinement"].as_str() {
        Some("seatbelt") => Ok(format!(
            "the VM process ran under its Seatbelt profile: it could not open files outside \
             its sandbox's, connect to any IP address, or start a process. The supervisor, \
             which holds the network, is not confined, and nothing limits CPU or I/O.{libraries}"
        )),
        Some("job") => Ok(format!(
            "the VM process ran in a Windows Job object that let it start no process, inside \
             the sandbox's, which keeps it and the supervisor from other windows, the \
             clipboard and the desktop. It could still open this user's files and reach the \
             network.{libraries}"
        )),
        Some("none") => Ok(format!(
            "nothing confines the VM process in this version. A guest that escapes the VM \
             lands in this user's account.{libraries}"
        )),
        other => {
            bail!("the shim's confinement record names {other:?}, which this enclo does not know")
        }
    }
}

/// Which resolver a sandbox's DNS goes to on this network now.
fn dns() -> Check {
    let resolver =
        enclo_net::dns::resolver_in_use(&enclo_net::dns::DEFAULT_UPSTREAMS, Duration::from_secs(1));
    Check::new("dns", Ok(resolver.to_string()))
}

/// What the shutdown check says of the sandbox's shutdown.
fn shutdown_detail(stopped: Stopped) -> Result<String> {
    if !stopped.was_running {
        bail!("the sandbox had stopped before it was told to");
    }
    if !stopped.clean {
        bail!(
            "the guest did not unmount its disk on the way down: {}",
            stopped.detail
        );
    }
    if stopped.forced {
        bail!("the VM had to be killed: {}", stopped.detail);
    }
    Ok("clean".to_owned())
}

/// What the boot check measured when it passed.
#[derive(Clone, Copy, Debug)]
struct Booted {
    /// From the start of the shim to the guest being ready for a command.
    boot_ms: f64,
    /// From the request of the one command to its result, the boot
    /// included.
    total_ms: u64,
    /// The memory of the sandbox that was booted, which is the default one.
    memory_mib: u32,
}

impl Booted {
    fn detail(self) -> String {
        format!(
            "a sandbox booted in {:.0} ms and ran a command, {} ms in all",
            self.boot_ms, self.total_ms
        )
    }

    /// The advice for a host that boots slowly, and nothing for one that
    /// does not. The check has passed either way: slow is not broken.
    fn slow_note(&self) -> Option<String> {
        if self.boot_ms <= SLOW_BOOT_MS {
            return None;
        }
        let slow = "this host boots slowly. On a virtual machine boot time grows with the \
                    sandbox's memory";
        Some(if self.memory_mib > FAST_BOOT_MEMORY_MIB {
            format!(
                "{slow}, and `enclo config set {} {FAST_BOOT_MEMORY_MIB}MiB`, or \
                 {}={FAST_BOOT_MEMORY_MIB}, makes new sandboxes boot faster",
                crate::config::MEMORY,
                store::MEMORY_VAR
            )
        } else {
            // Already at or under what the advice would name, so there is
            // no variable to offer, only the reason.
            format!("{slow}, and this one had {} MiB", self.memory_mib)
        })
    }
}

#[cfg(target_os = "macos")]
fn hypervisor(dist: &Dist) -> Result<String> {
    use std::process::Command;

    let fix = format!(
        "Install enclo again, with `brew reinstall enclo` or `make install`, or sign it \
         with `scripts/sign-macos.sh {}` from the enclo source tree",
        dist.shim.display()
    );
    let output = match Command::new("codesign")
        .args(["-d", "--entitlements", "-"])
        .arg(&dist.shim)
        .output()
    {
        Ok(output) => output,
        Err(err) => bail!("could not run codesign to read the shim's signature: {err}"),
    };
    // Depending on the macOS release the entitlements come out on stdout or
    // on stderr, so look in both.
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        bail!(
            "{} is not signed, and macOS only lets a signed binary create a VM. {fix}",
            dist.shim.display()
        );
    }
    if !text.contains(HYPERVISOR_ENTITLEMENT) {
        bail!(
            "{} is signed without the {HYPERVISOR_ENTITLEMENT} entitlement, so \
             Hypervisor.framework will refuse it. {fix}",
            dist.shim.display()
        );
    }
    Ok(format!(
        "the shim carries the {HYPERVISOR_ENTITLEMENT} entitlement"
    ))
}

/// The entitlements the shim is signed with, as `make shim` and a release
/// sign it.
#[cfg(target_os = "macos")]
const ENTITLEMENTS: &str = include_str!("../../../packaging/macos/hypervisor.entitlements");

/// What [`repair_hypervisor`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Repair {
    /// The shim was fine, or this is not macOS.
    Nothing,
    /// The shim had lost its entitlement and is signed again.
    Signed(PathBuf),
    /// It had lost it and could not be signed again: the one command that
    /// does it, for a person to run.
    Failed { why: String, command: String },
}

/// Gives the shim back the hypervisor entitlement when it has lost it,
/// which happens to a copy some tool re-signed or stripped. The shim
/// `enclo` runs is its own copy under `~/.enclo/dist`, which the user owns,
/// so an ad-hoc signature is all it takes, and that is what a release
/// ships. `enclo setup` calls this before its checks.
#[cfg(target_os = "macos")]
pub fn repair_hypervisor(home: &Home) -> Repair {
    use std::process::Command;

    let Ok(dist) = Dist::find(home) else {
        return Repair::Nothing;
    };
    if hypervisor(&dist).is_ok() {
        return Repair::Nothing;
    }
    let shim = dist.shim.clone();
    let command = format!(
        "codesign --force --sign - --entitlements <(printf '%s' '{}') {}",
        ENTITLEMENTS
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        shim.display()
    );
    let failed = |why: String| Repair::Failed {
        why,
        command: command.clone(),
    };
    let plist =
        std::env::temp_dir().join(format!("enclo-entitlements-{}.plist", std::process::id()));
    if let Err(err) = fs::write(&plist, ENTITLEMENTS) {
        return failed(format!("writing {}: {err}", plist.display()));
    }
    let signed = Command::new("codesign")
        .args(["--force", "--sign", "-", "--entitlements"])
        .arg(&plist)
        .arg(&shim)
        .output();
    let _ = fs::remove_file(&plist);
    match signed {
        Ok(out) if out.status.success() && hypervisor(&dist).is_ok() => Repair::Signed(shim),
        Ok(out) => failed(format!(
            "codesign failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(err) => failed(format!("could not run codesign: {err}")),
    }
}

#[cfg(not(target_os = "macos"))]
pub fn repair_hypervisor(_home: &Home) -> Repair {
    Repair::Nothing
}

/// Asks the Windows Hypervisor Platform whether its hypervisor runs. Its
/// library is loaded here, and not linked: on a machine without the
/// feature, enclo has to start to say how to enable it.
#[cfg(windows)]
fn hypervisor(_dist: &Dist) -> Result<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    /// `WHvGetCapability`, as winhvplatform.h declares it.
    type GetCapability =
        unsafe extern "system" fn(u32, *mut core::ffi::c_void, u32, *mut u32) -> i32;
    /// `WHvCapabilityCodeHypervisorPresent`.
    const HYPERVISOR_PRESENT: u32 = 0;
    const ENABLE: &str = "Enable it in an administrator's PowerShell with `Enable-WindowsOptionalFeature \
                          -Online -FeatureName HypervisorPlatform`, and restart";

    let name: Vec<u16> = std::ffi::OsStr::new("WinHvPlatform.dll")
        .encode_wide()
        .chain([0])
        .collect();
    // SAFETY: a NUL-terminated name, from System32 only.
    let library = unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if library.is_null() {
        bail!("the Windows Hypervisor Platform is not installed. {ENABLE}");
    }
    // SAFETY: a library that is loaded, and a NUL-terminated name.
    let Some(function) = (unsafe { GetProcAddress(library, c"WHvGetCapability".as_ptr().cast()) })
    else {
        bail!("WinHvPlatform.dll has no WHvGetCapability. {ENABLE}");
    };
    // SAFETY: the function has this signature, whatever GetProcAddress types
    // it as.
    let get: GetCapability = unsafe { std::mem::transmute(function) };
    let mut present = 0i32;
    let mut written = 0u32;
    // SAFETY: a buffer of the size given for a BOOL, and a place for the
    // size written.
    let result = unsafe {
        get(
            HYPERVISOR_PRESENT,
            (&mut present as *mut i32).cast(),
            size_of::<i32>() as u32,
            &mut written,
        )
    };
    if result < 0 {
        bail!("the Windows Hypervisor Platform did not answer (HRESULT {result:#x}). {ENABLE}");
    }
    if present == 0 {
        bail!(
            "the Windows Hypervisor Platform is installed and its hypervisor is not running. \
             Enable virtualization in the firmware, or nested virtualization if this machine is \
             itself a VM, and check that HypervisorPlatform is enabled. {ENABLE}"
        );
    }
    Ok("the Windows Hypervisor Platform's hypervisor is running".to_owned())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn hypervisor(_dist: &Dist) -> Result<String> {
    match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
    {
        Ok(_) => Ok("/dev/kvm opens for reading and writing".to_owned()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => bail!(
            "/dev/kvm does not exist. Enable virtualization in the firmware, or nested \
             virtualization if this machine is itself a VM, and load the kvm module"
        ),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => bail!(
            "/dev/kvm cannot be opened by this user. Add the user to the kvm group with \
             `sudo usermod -aG kvm $USER` and log in again"
        ),
        Err(err) => bail!("/dev/kvm cannot be opened: {err}"),
    }
}

/// Boots a sandbox made for the purpose, runs one command, shuts it down
/// and removes it. The shutdown's outcome is there when the boot passed,
/// and so is the VM process's confinement record, if it wrote one.
/// The root image sandboxes boot: here, or downloaded now when the release
/// pins it, saying how far the download is on stderr while it runs.
fn sandbox_image(dist: &Dist) -> Result<String> {
    let mut downloaded = false;
    loop {
        match crate::rootfs::ensure(dist, Some(std::time::Duration::from_secs(15))) {
            Ok(()) => break,
            Err(err)
                if crate::error::is_retry(&err)
                    && format!("{err}").starts_with(crate::rootfs::DOWNLOADING) =>
            {
                downloaded = true;
                let text = format!("{err}");
                eprintln!("{}", text.split(". ").next().unwrap_or(&text));
            }
            Err(err) => return Err(err),
        }
    }
    let size = fs::metadata(&dist.root_image).map_or(0, |m| m.len());
    Ok(format!(
        "{}{}, {:.1} GB",
        if downloaded { "downloaded " } else { "" },
        dist.root_image.display(),
        size as f64 / 1e9
    ))
}

fn boot(home: &Home, dist: &Dist) -> (Result<Booted>, Option<Result<Stopped>>, Option<Vec<u8>>) {
    let options = CreateOptions {
        label: Some("doctor".to_owned()),
        ..CreateOptions::default()
    };
    let meta = match store::create(home, dist, &options) {
        Ok(meta) => meta,
        Err(err) => return (Err(err), None, None),
    };
    let id = match SandboxId::parse(&meta.id) {
        Ok(id) => id,
        Err(err) => return (Err(err), None, None),
    };

    let outcome = run_probe(home, dist, &id).map(|(boot_ms, total_ms)| Booted {
        boot_ms,
        total_ms,
        memory_mib: meta.memory_mib,
    });
    // The way every sandbox ends after use: its processes get the usual
    // grace, and the guest unmounts its disk.
    let stopped = vm::shutdown(home, &id, 5000, enclo_ctl::Reason::Stop);
    // The sandbox is about to go, and its log is the evidence.
    if outcome.is_err() || !stopped.as_ref().is_ok_and(|s| s.clean) {
        let _ = fs::copy(home.sandbox(&id).shim_log(), home.root().join("doctor.log"));
    }
    let confined = fs::read(
        home.sandbox(&id)
            .run_dir()
            .join(enclo_ctl::files::CONFINEMENT),
    )
    .ok();
    let removed = store::remove(home, &id, true);
    let outcome = outcome.and_then(|booted| removed.map(|()| booted));
    match outcome {
        Ok(booted) => (Ok(booted), Some(stopped), confined),
        Err(err) => (Err(err), None, None),
    }
}

/// Runs `echo ok` in a sandbox. Returns how long the boot took and how long
/// the whole run did, both in milliseconds.
fn run_probe(home: &Home, dist: &Dist, id: &SandboxId) -> Result<(f64, u64)> {
    let mut command = CommandSpec::shell("echo ok");
    command.timeout_secs = BOOT_COMMAND_TIMEOUT_SECS;
    let number = exec::start(home, dist, id, &Request::one(command))?;
    // The command's timeout bounds the wait. The deadline is a second
    // guard, generous enough never to cut a slow machine short.
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    let progress = exec::wait_with_output(home, id, number, Offsets::default(), deadline, 4096)?;
    let log = home.root().join("doctor.log");
    let fix = format!(
        "The shim's log is kept in {}. If it names libkrun, install it with \
         `brew install libkrun` on macOS or scripts/install-libkrun.sh on Linux, then \
         install enclo again",
        log.display()
    );
    let Some(result) = progress.result else {
        exec::kill(home, id, Some(number))?;
        bail!("a sandbox did not finish `echo ok` in three minutes. {fix}");
    };
    if let Some(error) = &result.error {
        bail!("a sandbox did not boot: {error}. {fix}");
    }
    let printed = progress.stdout.to_text();
    if !result.succeeded() || printed != "ok\n" {
        bail!(
            "a sandbox booted but `echo ok` exited with status {} and printed {:?}. {fix}",
            result.exit_code,
            printed.chars().take(80).collect::<String>()
        );
    }
    Ok((result.boot_ms.unwrap_or(0.0), result.total_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn a_check_is_one_line_whatever_the_error_holds() {
        let check = Check::new(
            "boot",
            Err(anyhow::anyhow!(
                "no report.\n  Its log ends with:\n  line one\n  line two"
            )),
        );
        assert!(!check.ok);
        assert_eq!(
            check.line(),
            "FAIL  boot: no report. Its log ends with: line one line two"
        );
        let check = Check::new("boot", Ok("fine".to_owned()));
        assert_eq!(check.line(), "ok    boot: fine");
        assert_eq!(check.note_line(), None);
    }

    #[test]
    fn a_slow_boot_passes_and_is_told_how_to_be_faster() {
        let booted = |boot_ms, memory_mib| Booted {
            boot_ms,
            total_ms: boot_ms as u64 + 700,
            memory_mib,
        };
        // What this is for: 13 seconds on a virtual machine, with the default
        // 2048 MiB.
        let slow = booted(13_012.4, 2048);
        assert_eq!(
            slow.detail(),
            "a sandbox booted in 13012 ms and ran a command, 13712 ms in all"
        );
        let note = slow.slow_note().unwrap();
        assert_eq!(
            note,
            "this host boots slowly. On a virtual machine boot time grows with the sandbox's \
             memory, and `enclo config set sandbox.defaults.memory 1024MiB`, or \
             ENCLO_MEMORY_MIB=1024, makes new sandboxes boot faster"
        );
        let mut check = Check::new("boot", Ok(slow.detail()));
        check.note = Some(note);
        assert!(check.ok);
        assert!(check.line().starts_with("ok    boot: a sandbox booted"));
        let line = check.note_line().unwrap();
        assert!(
            line.starts_with("note  boot: this host boots slowly"),
            "{line}"
        );
        assert!(!line.contains('\n'));

        // A fast host hears nothing, at the limit included.
        assert_eq!(booted(180.0, 2048).slow_note(), None);
        assert_eq!(booted(SLOW_BOOT_MS, 4096).slow_note(), None);
        // A sandbox already as small as the advice is not told to shrink.
        for memory_mib in [1024, 512] {
            let note = booted(2500.0, memory_mib).slow_note().unwrap();
            assert!(note.starts_with("this host boots slowly"), "{note}");
            assert!(!note.contains("ENCLO_MEMORY_MIB"), "{note}");
            assert!(note.contains(&format!("{memory_mib} MiB")), "{note}");
        }
        assert!(
            booted(2500.0, 1025)
                .slow_note()
                .unwrap()
                .contains("ENCLO_MEMORY_MIB=1024")
        );
    }

    #[test]
    fn the_shutdown_check_passes_only_a_clean_one() {
        let stopped = |was_running, clean, forced| Stopped {
            was_running,
            clean,
            forced,
            detail: "umount /run/enclo/rw: Resource busy".to_owned(),
        };
        assert_eq!(
            shutdown_detail(stopped(true, true, false)).unwrap(),
            "clean"
        );
        let check = Check::new("shutdown", shutdown_detail(stopped(true, true, false)));
        assert_eq!(check.line(), "ok    shutdown: clean");
        let err = format!(
            "{:#}",
            shutdown_detail(stopped(true, false, false)).unwrap_err()
        );
        assert!(
            err.contains("did not unmount") && err.contains("Resource busy"),
            "{err}"
        );
        assert!(shutdown_detail(stopped(true, true, true)).is_err());
        assert!(shutdown_detail(stopped(false, true, false)).is_err());
    }

    // Unix paths and programs.
    #[cfg(unix)]
    #[test]
    fn the_confinement_check_says_what_held_the_vm_and_which_libkrun_it_ran() {
        let tmp = TempDir::new("doctor-confinement");
        let dev = Dist::in_dir(tmp.path());
        let seatbelt =
            br#"{"confinement":"seatbelt","libkrun":"/opt/homebrew/lib/libkrun.2.dylib"}"#;
        let detail = confinement_detail(Some(seatbelt), &dev).unwrap();
        assert!(
            detail.starts_with("the VM process ran under its Seatbelt profile"),
            "{detail}"
        );
        assert!(
            detail.ends_with("It ran libkrun from /opt/homebrew/lib/libkrun.2.dylib."),
            "{detail}"
        );
        let none = confinement_detail(Some(br#"{"confinement":"none"}"#), &dev).unwrap();
        assert!(none.contains("lands in this user's account"), "{none}");
        // An older shim writes nothing. That is said, and is no failure.
        let old = confinement_detail(None, &dev).unwrap();
        assert!(old.contains("predates the Seatbelt profile"), "{old}");
        assert!(confinement_detail(Some(b"{"), &dev).is_err());

        // A release layout: the shim in libexec, its libkrun in lib.
        let root = tmp.path().join("release");
        fs::create_dir_all(root.join("libexec")).unwrap();
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("lib/libkrun.2.dylib"), "").unwrap();
        let release = Dist {
            shim: root.join("libexec/enclo-shim"),
            ..dev.clone()
        };
        let err = format!(
            "{:#}",
            confinement_detail(Some(seatbelt), &release).unwrap_err()
        );
        assert!(err.contains("not the libkrun bundled in"), "{err}");
        let lib = root.join("lib").canonicalize().unwrap();
        let ours = format!(
            r#"{{"confinement":"seatbelt","libkrun":"{}/libkrun.2.dylib"}}"#,
            lib.display()
        );
        let detail = confinement_detail(Some(ours.as_bytes()), &release).unwrap();
        assert!(detail.ends_with("bundled with this release."), "{detail}");
        // The shim may name it by a path that is not canonical, as a
        // Windows shim does against a `\\?\` directory: still ours.
        let linked = tmp.path().join("linked");
        std::os::unix::fs::symlink(&root, &linked).unwrap();
        let roundabout = format!(
            r#"{{"confinement":"seatbelt","libkrun":"{}/lib/libkrun.2.dylib"}}"#,
            linked.display()
        );
        let detail = confinement_detail(Some(roundabout.as_bytes()), &release).unwrap();
        assert!(detail.ends_with("bundled with this release."), "{detail}");
    }

    #[test]
    fn a_missing_install_stops_at_the_first_check_and_names_the_fix() {
        let tmp = TempDir::new("doctor-missing");
        let home = Home::at(tmp.path());
        // An empty dist directory: found, and incomplete.
        fs::create_dir_all(tmp.path().join("dist/current")).unwrap();

        let mut seen = Vec::new();
        let passed = run(&home, &mut |check| seen.push(check.clone()));
        assert!(!passed);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].name, "runtime files");
        assert!(
            seen[0].detail.contains("make install"),
            "{}",
            seen[0].detail
        );
        assert!(!seen[0].detail.contains('\n'));
    }
}
