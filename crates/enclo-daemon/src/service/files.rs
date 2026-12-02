//! Files: one file in and out, a directory's entries, tar in and out, and
//! removal.
//!
//! One file goes through the commands of `transfer.rs`, as it did for the
//! interim MCP tools: base64 chunks in arguments to write, and a size line
//! and base64 to read, so a path never meets a shell. A directory's entries
//! and a removal are two more fixed scripts that take the path as `$1`. A
//! tree goes as tar, through the agent's `tar-in` and `tar-out` helpers.
//!
//! Everything that comes back is the guest's output and is parsed as
//! untrusted: sizes and names are checked, and nothing is built from them
//! but the reply.
//!
//! What this file leaves out: host mounts, which milestones 1 and 2 do not
//! have (D31).

use std::io::Read;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use enclo_api::types::{FileContent, FileEntry, FileList, FileRemoved, FileWritten, TarSummary};

use super::Daemon;
use super::execs::{data, start_request};
use crate::error::{Code, coded};
use crate::exec::{self, CommandSpec, Offsets, Request, Status};
use crate::home::Dist;
use crate::id::SandboxId;
use crate::output::cap_middle;
use crate::pull::TarOut;
use crate::push::{self, check_guest_path};
use crate::{base64, transfer, vm};

/// How long one transfer of one file may take.
const TRANSFER_WAIT: Duration = Duration::from_secs(60);
/// How much of a failed transfer's error output is passed on.
const ERROR_CAP: usize = 2_000;
/// The most entries a listing returns.
pub const MAX_ENTRIES: usize = 10_000;

/// What the commands of one transfer printed and how the last one ended.
struct Transferred {
    result: exec::ExecResult,
    stdout: Vec<u8>,
    stderr: String,
}

impl Transferred {
    /// Why it failed, in a few words, for an error. The words the MCP
    /// tools used when they ran the transfer themselves.
    fn why(&self) -> String {
        let said = self.stderr.trim();
        let said = if said.is_empty() {
            String::new()
        } else {
            format!(", and the sandbox said: {said}")
        };
        match self.result.status {
            Status::Exited => format!("exit code {}{said}", self.result.exit_code),
            Status::Signaled => {
                format!("killed by signal {}{said}", self.result.signal.unwrap_or(0))
            }
            Status::TimedOut => format!("it timed out{said}"),
            Status::SandboxStopped => {
                format!("the sandbox shut itself down or restarted in the middle of it{said}")
            }
            Status::Failed | Status::NotRun => self
                .result
                .error
                .clone()
                .unwrap_or_else(|| "enclo could not run it".to_owned()),
        }
    }
}

/// Runs the commands of `request` one after another, each as an exec of
/// its own, until one fails.
fn transfer(d: &Daemon, id: &SandboxId, request: &Request, what: &str) -> Result<Transferred> {
    let deadline = Instant::now() + TRANSFER_WAIT;
    let max = request.output_limit_bytes as usize;
    let (mut stdout, mut stderr, mut last) = (Vec::new(), String::new(), None);
    for command in &request.commands {
        let one = Request {
            commands: vec![command.clone()],
            ..request.clone()
        };
        let number = start_request(d, id, &one, deadline)?;
        let progress =
            exec::wait_with_output(&d.home, id, number, Offsets::default(), deadline, max)?;
        let Some(result) = progress.result else {
            let _ = exec::kill(&d.home, id, Some(number));
            return Err(coded(
                Code::Unavailable,
                format!(
                    "{what} took longer than {}s in sandbox {id} and was stopped",
                    TRANSFER_WAIT.as_secs()
                ),
            ));
        };
        if result.stdout_truncated || progress.stdout.omitted > 0 {
            bail!("sandbox {id} answered with more output than {what} can produce");
        }
        stdout.extend(progress.stdout.head);
        stderr.push_str(&progress.stderr.to_text());
        let succeeded = result.status == Status::Exited && result.exit_code == 0;
        last = Some(result);
        if !succeeded {
            break;
        }
    }
    let result = last.ok_or_else(|| anyhow!("{what} has no command to run"))?;
    Ok(Transferred {
        result,
        stdout,
        stderr: cap_middle(stderr.as_bytes(), ERROR_CAP).to_text(),
    })
}

fn succeeded(done: &Transferred) -> bool {
    done.result.status == Status::Exited && done.result.exit_code == 0
}

/// Writes `content` to `path` in the sandbox, replacing what is there.
pub fn write(d: &Daemon, id: &SandboxId, path: &str, content: &[u8]) -> Result<FileWritten> {
    let request = transfer::write_request(path, content)
        .map_err(|e| coded(Code::InvalidArgument, format!("{e:#}")))?;
    let done = transfer(d, id, &request, "writing the file")?;
    let incomplete = "The file may be missing or incomplete";
    if !succeeded(&done) {
        return Err(coded(
            Code::Internal,
            format!(
                "{path} could not be written in sandbox {id}: {}. {incomplete}",
                done.why()
            ),
        ));
    }
    let size = transfer::written_size(&done.stdout)?;
    if size != content.len() as u64 {
        return Err(coded(
            Code::Internal,
            format!(
                "{path} in sandbox {id} is {size} bytes after writing {}. {incomplete}",
                content.len()
            ),
        ));
    }
    Ok(FileWritten {
        path: path.to_owned(),
        bytes: size,
    })
}

/// Reads the first `max_bytes` of the file at `path`.
pub fn read(d: &Daemon, id: &SandboxId, path: &str, max_bytes: u64) -> Result<FileContent> {
    if max_bytes > transfer::MAX_READ_BYTES {
        return Err(coded(
            Code::InvalidArgument,
            format!(
                "`max_bytes` is at most {}, got {max_bytes}",
                transfer::MAX_READ_BYTES
            ),
        ));
    }
    let request = transfer::read_request(path, max_bytes)
        .map_err(|e| coded(Code::InvalidArgument, format!("{e:#}")))?;
    let done = transfer(d, id, &request, "reading the file")?;
    if !succeeded(&done) {
        let known = match done.result.status {
            Status::Exited => transfer::read_failure(done.result.exit_code, path, id.as_str()),
            _ => None,
        };
        return Err(match known {
            Some(why) if why.contains("does not exist") => coded(Code::NotFound, why),
            Some(why) => coded(Code::InvalidArgument, why),
            None => coded(
                Code::Internal,
                format!("{path} could not be read in sandbox {id}: {}", done.why()),
            ),
        });
    }
    let file = transfer::parse_read(&done.stdout, max_bytes)?;
    let size = file.size.max(file.bytes.len() as u64);
    Ok(FileContent {
        path: path.to_owned(),
        size,
        truncated: (file.bytes.len() as u64) < size,
        data: data(&file.bytes),
    })
}

/// The script that lists a directory: for each entry its size, its mode in
/// hex, its time, and its name in base64, so no name can break a line.
const LIST_SCRIPT: &str = r#"cd -- "$1" 2>/dev/null || { [ -e "$1" ] && exit 67; exit 66; }
for f in * .[!.]* ..?*; do
  [ -e "$f" ] || [ -L "$f" ] || continue
  printf '%s ' "$(stat -c '%s %f %Y' -- "$f")"
  printf '%s' "$f" | base64 -w 0
  echo
done"#;

/// The entries of the directory at `path`.
pub fn list(d: &Daemon, id: &SandboxId, path: &str) -> Result<FileList> {
    check_guest_path(path, "the path")?;
    let mut command = CommandSpec::argv(vec![
        "sh".to_owned(),
        "-c".to_owned(),
        LIST_SCRIPT.to_owned(),
        "enclo-list".to_owned(),
        path.to_owned(),
    ]);
    command.timeout_secs = TRANSFER_WAIT.as_secs();
    let mut request = Request::one(command);
    request.output_limit_bytes = 8 * 1024 * 1024;
    let done = transfer(d, id, &request, "listing the directory")?;
    if !succeeded(&done) {
        return Err(match (done.result.status, done.result.exit_code) {
            (Status::Exited, 66) => coded(
                Code::NotFound,
                format!("{path} does not exist in sandbox {id}"),
            ),
            (Status::Exited, 67) => coded(
                Code::InvalidArgument,
                format!("{path} in sandbox {id} is not a directory"),
            ),
            _ => coded(
                Code::Internal,
                format!("{path} could not be listed in sandbox {id}: {}", done.why()),
            ),
        });
    }
    let mut entries = parse_list(&done.stdout)?;
    entries.truncate(MAX_ENTRIES);
    Ok(FileList {
        path: path.to_owned(),
        entries,
    })
}

/// Reads what [`LIST_SCRIPT`] prints.
fn parse_list(stdout: &[u8]) -> Result<Vec<FileEntry>> {
    let malformed = || anyhow!("the sandbox's listing is not what the listing prints");
    let mut entries = Vec::new();
    for line in stdout.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let text = std::str::from_utf8(line).map_err(|_| malformed())?;
        let mut parts = text.split(' ');
        let (Some(size), Some(mode), Some(time), Some(name), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(malformed());
        };
        let size: u64 = size.parse().map_err(|_| malformed())?;
        let mode = u32::from_str_radix(mode, 16).map_err(|_| malformed())?;
        let modified: i64 = time.parse().map_err(|_| malformed())?;
        let name = base64::decode(name.as_bytes()).map_err(|_| malformed())?;
        let kind = match mode & 0o170000 {
            0o100000 => "file",
            0o040000 => "dir",
            0o120000 => "link",
            _ => "other",
        };
        entries.push(FileEntry {
            name: String::from_utf8_lossy(&name).into_owned(),
            kind: kind.to_owned(),
            size,
            modified,
        });
    }
    Ok(entries)
}

/// Removes the file or tree at `path`.
pub fn remove(d: &Daemon, id: &SandboxId, path: &str) -> Result<FileRemoved> {
    check_guest_path(path, "the path")?;
    if path.trim_end_matches('/').is_empty() {
        return Err(coded(
            Code::InvalidArgument,
            "the root of the sandbox cannot be removed. Remove the sandbox instead",
        ));
    }
    let mut command = CommandSpec::argv(vec![
        "sh".to_owned(),
        "-c".to_owned(),
        r#"[ -e "$1" ] || [ -L "$1" ] || exit 66; rm -rf -- "$1""#.to_owned(),
        "enclo-rm".to_owned(),
        path.to_owned(),
    ]);
    command.timeout_secs = TRANSFER_WAIT.as_secs();
    let done = transfer(d, id, &Request::one(command), "removing the path")?;
    if !succeeded(&done) {
        return Err(match (done.result.status, done.result.exit_code) {
            (Status::Exited, 66) => coded(
                Code::NotFound,
                format!("{path} does not exist in sandbox {id}"),
            ),
            _ => coded(
                Code::Internal,
                format!(
                    "{path} could not be removed in sandbox {id}: {}",
                    done.why()
                ),
            ),
        });
    }
    Ok(FileRemoved {
        path: path.to_owned(),
    })
}

/// Unpacks the tar stream `source` under `dest`, merged over what is there.
pub fn tar_in(d: &Daemon, id: &SandboxId, dest: &str, source: &mut dyn Read) -> Result<TarSummary> {
    let dist = Dist::find(&d.home)?;
    let reserved = super::sandboxes::admit(d, id)?;
    let mut booted = false;
    let (exec, told) = push::tar_in(
        &d.home,
        &dist,
        id,
        dest,
        Instant::now() + vm::START_WAIT,
        &mut |_| booted = true,
        source,
    )?;
    if booted && reserved.is_some() {
        super::sandboxes::booted(d, id);
    }
    Ok(TarSummary {
        path: told.path.clone().unwrap_or_else(|| dest.to_owned()),
        exec,
        files: told.files,
        dirs: told.dirs,
        links: told.links,
        bytes: told.bytes,
        skipped: told.skipped,
    })
}

/// Starts sending `path` as a tar stream.
pub fn tar_out(d: &Daemon, id: &SandboxId, path: &str) -> Result<TarOut> {
    let dist = Dist::find(&d.home)?;
    let reserved = super::sandboxes::admit(d, id)?;
    let out = TarOut::open(&d.home, &dist, id, path, Instant::now() + vm::START_WAIT)?;
    if reserved.is_some() {
        super::sandboxes::booted(d, id);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listing_is_read_strictly_and_names_come_back_whole() {
        let name = base64::encode("a b\nc".as_bytes());
        let text = format!("12 81a4 1700000000 {name}\n0 41ed 1700000001 ZGly\n");
        let entries = parse_list(text.as_bytes()).unwrap();
        assert_eq!(entries[0].name, "a b\nc");
        assert_eq!((entries[0].kind.as_str(), entries[0].size), ("file", 12));
        assert_eq!(
            (entries[1].name.as_str(), entries[1].kind.as_str()),
            ("dir", "dir")
        );
        assert!(parse_list(b"12 81a4 1700000000\n").is_err());
        assert!(parse_list(b"x 81a4 1 ZGly\n").is_err());
    }
}
