//! The files a serving supervisor writes for others to read: `vm.json`
//! while the VM is up, `last.json` once it is gone, and each exec's request
//! and record.
//!
//! Each is written whole or not at all, to a temporary name and then renamed
//! over the real one, because a reader may look at any moment and must never
//! see half a file. They are private to their owner: a command's arguments
//! and output can hold secrets.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use enclo_ctl::{LastShutdown, VmState, files};
use serde::Serialize;

/// Writes `value` as JSON to `path`, by a temporary file and a rename.
pub fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut text = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    text.push(b'\n');
    let mut partial = path.as_os_str().to_owned();
    partial.push(format!(".tmp{}", std::process::id()));
    let partial = PathBuf::from(partial);
    let written = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)
        .and_then(|mut file| file.write_all(&text));
    let published = written.and_then(|()| fs::rename(&partial, path));
    if published.is_err() {
        let _ = fs::remove_file(&partial);
    }
    published
}

/// Sets the modification time of `path` to now, creating it if missing.
pub fn touch(path: &Path) -> io::Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    file.set_modified(SystemTime::now())
}

pub fn write_vm_state(run_dir: &Path, state: &VmState) -> io::Result<()> {
    write_json(&run_dir.join(files::VM_STATE), state)
}

pub fn write_last(run_dir: &Path, last: &LastShutdown) -> io::Result<()> {
    write_json(&run_dir.join(files::LAST_SHUTDOWN), last)
}

/// Removes a file if it is there.
pub fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Reads a file this module wrote.
#[cfg(test)]
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = fs::File::open(path)?;
    serde_json::from_reader(file).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use enclo_ctl::{Reason, VmPhase};

    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("enclo-state-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_state_file_is_private_and_replaced_whole() {
        let dir = dir("vm");
        let mut state = VmState {
            v: 1,
            state: VmPhase::Booting,
            pid: 1,
            vm_pid: None,
            pgid: 1,
            started_unix_ms: 1,
            ready_unix_ms: None,
            boot_ms: None,
            shim_version: "0.1.0".into(),
            agent_version: None,
            ctl_protocol: 1,
            idle_timeout_secs: 900,
            spec: "/x/spec.json".into(),
        };
        write_vm_state(&dir, &state).unwrap();
        state.state = VmPhase::Running;
        write_vm_state(&dir, &state).unwrap();
        let path = dir.join(files::VM_STATE);
        assert_eq!(read_json::<VmState>(&path).unwrap(), state);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Nothing is left under a temporary name.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn last_json_says_each_reason_in_its_own_word() {
        let dir = dir("last");
        for (reason, word) in [
            (Reason::Stop, "stop"),
            (Reason::Idle, "idle"),
            (Reason::Signal, "signal"),
            (Reason::Remove, "remove"),
            (Reason::Run, "run"),
            (Reason::Removed, "removed"),
            (Reason::Upgrade, "upgrade"),
            (Reason::Guest, "guest"),
            (Reason::VmDied, "vm_died"),
            (Reason::BootFailed, "boot_failed"),
            (Reason::HostDiskLow, "host_disk_low"),
            (Reason::Lost, "lost"),
        ] {
            let last = LastShutdown {
                v: 1,
                reason,
                clean: true,
                forced: false,
                detail: String::new(),
                started_unix_ms: 1,
                ended_unix_ms: 2,
                uptime_ms: 1,
                boot_ms: None,
                execs_total: 0,
                net: None,
            };
            write_last(&dir, &last).unwrap();
            let text = fs::read_to_string(dir.join(files::LAST_SHUTDOWN)).unwrap();
            assert!(text.contains(&format!("\"reason\": \"{word}\"")), "{text}");
            assert_eq!(reason.as_str(), word);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn touch_makes_the_file_and_moves_its_time() {
        let dir = dir("touch");
        let path = dir.join("used");
        touch(&path).unwrap();
        let old = SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        touch(&path).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(modified > old + std::time::Duration::from_secs(3000));
        fs::remove_dir_all(dir).unwrap();
    }
}
