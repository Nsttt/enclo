//! The Seatbelt profile the VM process puts itself under on macOS.
//!
//! A guest that breaks out of the VM lands in the VM process. On Linux,
//! seccomp and Landlock are meant to hold it there, in milestone 2. macOS
//! has neither, and Seatbelt is the one thing it offers: a profile the
//! process applies to itself, after which the kernel refuses whatever the
//! profile does not allow. The profile is `vm.sb`, beside this file, and it
//! says what it allows and why.
//!
//! [`confine`] is called by `vm.rs` after the spec is read and before
//! libkrun is given the VM. Two things happen first, because the profile
//! names neither directory they come from:
//!
//! - libkrun is already loaded, since the binary links it.
//! - libkrunfw, the guest kernel, is loaded here, by the name libkrun
//!   itself asks for. libkrun opens it by name while it creates the VM, and
//!   then finds the copy already in the process. Both files are also in the
//!   profile, by their real paths, in case it reads them again.
//!
//! Then the profile goes on. If it does not, the VM process ends with the
//! reason and the sandbox does not boot: a sandbox that would run
//! unconfined where the release says it is confined is worse than one that
//! does not run.
//!
//! What it holds and what it does not, as run on macOS 27.0.1 with the
//! milestone 1 shim (docs/design/07-security.md has the run):
//!
//! - Refused: reading or writing any file outside the three images, the
//!   two libraries and the run directory, IP connections and listeners of
//!   any kind, Unix sockets outside the run directory, starting a process.
//! - Not refused: creating an IP socket. Seatbelt checks `connect`, `bind`
//!   and `sendto`, not `socket`, so the socket exists and cannot be used.
//!   The metadata of any path, which says that a file exists and how big
//!   it is. Whatever Apple's `system.sb` allows every sandboxed process,
//!   which nobody here has read rule by rule.
//!
//! Seatbelt is an interface Apple does not support for third parties.
//! `sandbox_init_with_parameters` is exported by libSystem and is what
//! Chromium has used for years, and the profile language is the one
//! `sandbox-exec` reads. An OS update can change either, and the sandbox
//! then does not boot, with the reason in the shim's log.
//!
//! On Windows the VM process puts itself in a Job object of its own, which
//! lets it start no process. The sandbox's job, which the daemon puts the
//! supervisor in and the VM process inherits, keeps both from the desktop:
//! no other window, no clipboard. That is all they hold: the process can
//! still open whatever files this user can and reach the network. See
//! [`confine`] there.
//!
//! On Linux this module does nothing yet, and says so in the record.

use std::path::PathBuf;

use anyhow::Result;
use serde::Serialize;

use crate::spec::Spec;

/// What the VM process writes to `confinement.json` in the run directory
/// once it is confined, for `enclo doctor` to read. It is written after the
/// profile applied, so a record that says `seatbelt` is one the profile
/// allowed to be written.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Record {
    /// `seatbelt` on macOS, `job` on Windows, `none` where this build
    /// applies nothing.
    pub confinement: &'static str,
    /// The real path of the libkrun this process runs, so a check can tell
    /// a bundled library from one installed elsewhere on the system.
    pub libkrun: Option<PathBuf>,
    /// The same, for libkrunfw.
    pub libkrunfw: Option<PathBuf>,
}

/// Loads the libraries and applies the profile, as the module comment
/// says. An error means the profile is not in force, and the caller must
/// not boot.
#[cfg(target_os = "macos")]
pub fn confine(spec: &Spec) -> Result<Record> {
    use anyhow::Context;

    let (libkrun, libkrunfw) = mac::load_libraries()?;
    let real = |what: &str, path: &std::path::Path| {
        path.canonicalize()
            .with_context(|| format!("resolving the {what} {}", path.display()))
    };
    let params = [
        ("SYSTEM_IMAGE", real("system image", &spec.system_image)?),
        ("ROOT_IMAGE", real("root image", &spec.root_image)?),
        ("WRITABLE_DISK", real("writable disk", &spec.writable_disk)?),
        // The process has already moved into the run directory.
        ("RUN_DIR", real("run directory", std::path::Path::new("."))?),
        ("LIBKRUN", libkrun.clone()),
        ("LIBKRUNFW", libkrunfw.clone()),
    ];
    mac::apply(PROFILE, &params).context(
        "the Seatbelt profile of the VM process did not apply, and a sandbox does not boot \
         without it",
    )?;
    Ok(Record {
        confinement: "seatbelt",
        libkrun: Some(libkrun),
        libkrunfw: Some(libkrunfw),
    })
}

/// Linux confinement is milestone 2. Nothing is applied yet.
/// Puts the process in a Job object that allows one process, itself, and
/// finds the two libraries it runs. The job has no UI limits: Windows
/// refuses them on a nested job, and the sandbox's own job, which this one
/// nests in, has them. No handle to it is kept: one could change its
/// limits. The job's handle is kept for the life of the process, so the
/// limits hold until it ends. An error means the job is not in force, and
/// the caller must not boot.
#[cfg(windows)]
pub fn confine(_spec: &Spec) -> Result<Record> {
    use anyhow::Context;
    windows::enter_job().context(
        "the Job object of the VM process could not be set up, and a sandbox does not boot \
         without it",
    )?;
    Ok(Record {
        confinement: "job",
        libkrun: windows::module_path("krun.dll"),
        libkrunfw: windows::module_path("libkrunfw.dll"),
    })
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
        JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleW, LoadLibraryW,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    pub(super) fn enter_job() -> io::Result<()> {
        // SAFETY: no attributes and no name: a job of this process's own.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let applied = (|| {
            // SAFETY: an all-zero struct is valid, and the fields set below
            // say what is limited.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
            limits.BasicLimitInformation.ActiveProcessLimit = 1;
            // SAFETY: a job handle and a struct of the size given.
            if unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the job and this process's pseudo-handle.
            if unsafe { AssignProcessToJobObject(job, GetCurrentProcess()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })();
        // Closed whatever happened. Being in the job keeps it, and its
        // limits, for as long as this process lives, and a handle left open
        // here could be used to lift them by whatever got out of the VM.
        // SAFETY: the handle this function made, closed once.
        unsafe { CloseHandle(job) };
        applied
    }

    /// Where the DLL called `name` was loaded from, loading it first if it
    /// is not yet: libkrun loads libkrunfw only once the VM is being made.
    pub(super) fn module_path(name: &str) -> Option<PathBuf> {
        let wide: Vec<u16> = std::ffi::OsStr::new(name)
            .encode_wide()
            .chain([0])
            .collect();
        // SAFETY: a NUL-terminated name.
        let mut module = unsafe { GetModuleHandleW(wide.as_ptr()) };
        if module.is_null() {
            // SAFETY: as above. Loaded once and kept, which is what libkrun
            // does with it a moment later.
            module = unsafe { LoadLibraryW(wide.as_ptr()) };
        }
        if module.is_null() {
            return None;
        }
        let mut path = vec![0u16; 32 * 1024];
        // SAFETY: a loaded module and a buffer of the length given.
        let len = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) };
        (len > 0).then(|| std::ffi::OsString::from_wide(&path[..len as usize]).into())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn confine(_spec: &Spec) -> Result<Record> {
    Ok(Record {
        confinement: "none",
        libkrun: None,
        libkrunfw: None,
    })
}

/// The profile, with its parameters still to be filled in.
#[cfg(target_os = "macos")]
pub const PROFILE: &str = include_str!("vm.sb");

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr;

    use anyhow::{Context, Result, bail};

    /// The name libkrun opens the guest kernel library by, on macOS.
    const LIBKRUNFW: &CStr = c"libkrunfw.6.dylib";

    unsafe extern "C" {
        // From libSystem. Not in Apple's public headers. `flags` 0 means
        // `profile` is the text of a profile, and `parameters` is a list of
        // names and values, ended by a null pointer.
        fn sandbox_init_with_parameters(
            profile: *const c_char,
            flags: u64,
            parameters: *const *const c_char,
            errorbuf: *mut *mut c_char,
        ) -> c_int;
        fn sandbox_free_error(errorbuf: *mut c_char);
    }

    /// Applies `profile` to this process, for good, with each `(name,
    /// path)` as a parameter the profile reads with `(param "name")`.
    pub fn apply(profile: &str, params: &[(&str, PathBuf)]) -> Result<()> {
        let profile = CString::new(profile).context("the profile holds a NUL byte")?;
        let mut owned = Vec::with_capacity(params.len() * 2);
        for (name, path) in params {
            owned.push(CString::new(*name).context("a parameter name holds a NUL byte")?);
            owned.push(
                CString::new(path.as_os_str().as_bytes())
                    .with_context(|| format!("{name} holds a NUL byte"))?,
            );
        }
        let mut list: Vec<*const c_char> = owned.iter().map(|s| s.as_ptr()).collect();
        list.push(ptr::null());

        let mut error: *mut c_char = ptr::null_mut();
        // SAFETY: every pointer is to a NUL-terminated string that outlives
        // the call, the list ends with a null pointer, and `error` is a
        // place for the library to put a string it allocated.
        let rc =
            unsafe { sandbox_init_with_parameters(profile.as_ptr(), 0, list.as_ptr(), &mut error) };
        if rc == 0 {
            return Ok(());
        }
        let reason = if error.is_null() {
            "no reason given".to_owned()
        } else {
            // SAFETY: the library set `error` to a NUL-terminated string,
            // which is read once and then handed back to be freed.
            let text = unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned();
            unsafe { sandbox_free_error(error) };
            text
        };
        bail!("sandbox_init_with_parameters returned {rc}: {reason}")
    }

    /// Loads libkrunfw the way libkrun will, and returns the real paths of
    /// both libraries.
    pub fn load_libraries() -> Result<(PathBuf, PathBuf)> {
        // SAFETY: a NUL-terminated name and valid flags. The handle is
        // kept open for the life of the process on purpose.
        let fw = unsafe { libc::dlopen(LIBKRUNFW.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
        if fw.is_null() {
            bail!(
                "could not load {}: {}",
                LIBKRUNFW.to_string_lossy(),
                dl_error()
            );
        }
        let libkrunfw = image_of(fw, c"krunfw_get_kernel")?;
        let libkrun = image_of(libc::RTLD_DEFAULT, c"krun_vmm_builder_new")?;
        Ok((libkrun, libkrunfw))
    }

    /// The real path of the loaded image that defines `symbol`.
    fn image_of(handle: *mut c_void, symbol: &CStr) -> Result<PathBuf> {
        // SAFETY: a handle dlopen returned, or RTLD_DEFAULT, and a
        // NUL-terminated name.
        let address = unsafe { libc::dlsym(handle, symbol.as_ptr()) };
        if address.is_null() {
            bail!(
                "{} is not defined: {}",
                symbol.to_string_lossy(),
                dl_error()
            );
        }
        // SAFETY: `Dl_info` is plain data that dladdr fills in, and
        // all-zero bytes are a valid value of it.
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: `address` is inside a loaded image, and `info` is ours.
        if unsafe { libc::dladdr(address, &mut info) } == 0 || info.dli_fname.is_null() {
            bail!(
                "could not tell which library defines {}",
                symbol.to_string_lossy()
            );
        }
        // SAFETY: dyld's own NUL-terminated copy of the image's path.
        let name = unsafe { CStr::from_ptr(info.dli_fname) };
        let path = Path::new(std::ffi::OsStr::from_bytes(name.to_bytes()));
        path.canonicalize()
            .with_context(|| format!("resolving {}", path.display()))
    }

    fn dl_error() -> String {
        // SAFETY: dlerror returns null or a NUL-terminated string that
        // stays valid until the next dl call on this thread.
        let error = unsafe { libc::dlerror() };
        if error.is_null() {
            "no reason given".to_owned()
        } else {
            unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned()
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::process::Command;

    use super::*;

    /// Set in the child process of the test below: the directory it works in.
    const CHILD_ENV: &str = "ENCLO_SEATBELT_TEST_DIR";
    /// The name of the test that the child runs, as the harness knows it.
    const CHILD_TEST: &str = "seatbelt::tests::child";

    struct Layout {
        base: PathBuf,
    }

    impl Layout {
        fn system(&self) -> PathBuf {
            self.base.join("system.erofs")
        }
        fn root(&self) -> PathBuf {
            self.base.join("rootfs.erofs")
        }
        fn writable(&self) -> PathBuf {
            self.base.join("disk.ext4")
        }
        fn run_dir(&self) -> PathBuf {
            self.base.join("run")
        }
        fn outside(&self) -> PathBuf {
            self.base.join("outside")
        }
    }

    /// The other half of the test below. It is a test of its own so the
    /// harness can run it alone in a fresh process, and it does nothing
    /// when it is run any other way.
    #[test]
    fn child() {
        let Some(base) = std::env::var_os(CHILD_ENV) else {
            return;
        };
        let layout = Layout {
            base: PathBuf::from(base),
        };
        let params = [
            ("SYSTEM_IMAGE", layout.system()),
            ("ROOT_IMAGE", layout.root()),
            ("WRITABLE_DISK", layout.writable()),
            ("RUN_DIR", layout.run_dir()),
            // Any two files: the libraries matter to the VM, not here.
            ("LIBKRUN", layout.system()),
            ("LIBKRUNFW", layout.root()),
        ];
        mac::apply(PROFILE, &params).expect("the profile did not apply");

        let mut report = String::new();
        let mut say = |what: &str, allowed: bool| {
            report.push_str(&format!(
                "{what}: {}\n",
                if allowed { "allowed" } else { "refused" }
            ));
        };
        say("read system image", fs::read(layout.system()).is_ok());
        say("read root image", fs::read(layout.root()).is_ok());
        say(
            "write writable disk",
            fs::OpenOptions::new()
                .write(true)
                .open(layout.writable())
                .and_then(|mut f| f.write_all(b"x"))
                .is_ok(),
        );
        say(
            "write in run dir",
            fs::write(layout.run_dir().join("mark"), "x").is_ok(),
        );
        say(
            "unix socket in run dir",
            UnixStream::connect(layout.run_dir().join("agent.sock")).is_ok(),
        );
        say(
            "read outside",
            fs::read(layout.outside().join("secret")).is_ok(),
        );
        say(
            "write outside",
            fs::write(layout.outside().join("new"), "x").is_ok(),
        );
        say(
            "list home",
            fs::read_dir(std::env::var_os("HOME").unwrap()).is_ok(),
        );
        say(
            "unix socket outside",
            UnixStream::connect(layout.outside().join("other.sock")).is_ok(),
        );
        // The parent listens on this port, and left its number in the run
        // directory.
        let port = fs::read_to_string(layout.run_dir().join("port")).unwrap();
        say(
            "tcp to loopback",
            TcpStream::connect(("127.0.0.1", port.trim().parse::<u16>().unwrap())).is_ok(),
        );
        say(
            "udp to a public address",
            std::net::UdpSocket::bind("0.0.0.0:0")
                .and_then(|s| s.send_to(b"x", "1.1.1.1:53"))
                .is_ok(),
        );
        say(
            "start a process",
            Command::new("/bin/echo").output().is_ok(),
        );
        print!("{report}");
    }

    #[test]
    fn a_confined_process_reaches_its_own_files_and_nothing_else() {
        let base = std::env::temp_dir().join(format!("enclo-seatbelt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        // Seatbelt matches real paths, and the temporary directory of macOS
        // is behind a symlink.
        let layout = Layout {
            base: base.canonicalize().unwrap(),
        };
        fs::create_dir(layout.run_dir()).unwrap();
        fs::create_dir(layout.outside()).unwrap();
        for file in [layout.system(), layout.root(), layout.writable()] {
            fs::write(file, "image").unwrap();
        }
        fs::write(layout.outside().join("secret"), "secret").unwrap();
        let _agent = UnixListener::bind(layout.run_dir().join("agent.sock")).unwrap();
        let _other = UnixListener::bind(layout.outside().join("other.sock")).unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        fs::write(
            layout.run_dir().join("port"),
            tcp.local_addr().unwrap().port().to_string(),
        )
        .unwrap();

        let output = Command::new(std::env::current_exe().unwrap())
            .args([CHILD_TEST, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD_ENV, &layout.base)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "the child failed: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected = [
            ("read system image", "allowed"),
            ("read root image", "allowed"),
            ("write writable disk", "allowed"),
            ("write in run dir", "allowed"),
            ("unix socket in run dir", "allowed"),
            ("read outside", "refused"),
            ("write outside", "refused"),
            ("list home", "refused"),
            ("unix socket outside", "refused"),
            ("tcp to loopback", "refused"),
            ("udp to a public address", "refused"),
            ("start a process", "refused"),
        ];
        for (what, verdict) in expected {
            let line = format!("{what}: {verdict}");
            assert!(stdout.contains(&line), "expected `{line}` in:\n{stdout}");
        }
        assert!(!layout.outside().join("new").exists());
        let mut secret = String::new();
        fs::File::open(layout.outside().join("secret"))
            .unwrap()
            .read_to_string(&mut secret)
            .unwrap();
        assert_eq!(secret, "secret");
        drop(tcp);
        fs::remove_dir_all(&layout.base).unwrap();
    }

    #[test]
    fn a_profile_that_does_not_parse_is_an_error_and_names_the_reason() {
        // A profile that applied would stay on the test process for good,
        // which is why the test above runs in a child. This one cannot
        // apply, so it is safe to try here, and it shows what the VM
        // process reports.
        let err = mac::apply("(version 1)(deny default)(allow nonsense-operation)", &[])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("sandbox_init_with_parameters returned"),
            "{err}"
        );
        assert!(err.contains("nonsense-operation"), "{err}");
    }
}
