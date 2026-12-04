//! `enclo push`: a host directory into a sandbox, as a tar stream.
//!
//! The tree is packed on the host by `enclo_tar::pack`, with the paths that
//! `.gitignore` and `--exclude` leave out never read, and sent as the stdin
//! of the agent's `tar-in` helper over one control connection. The helper
//! extracts it under the destination, merged over what is there, with
//! nothing deleted. A push that is cut short leaves only whole files, and
//! the same push again makes the tree whole.
//!
//! The stream code that `pull` uses too is here: starting a helper and
//! reading how it ended.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use enclo_ctl::{Event, Frame, Request, StreamReply, StreamRequest};
use serde::Deserialize;

use crate::ctl::Conn;
use crate::error::{Code, coded};
use crate::exec::ExecResult;
use crate::home::{Dist, Home};
use crate::id::SandboxId;
use crate::ignore::Rules;
use crate::output;
use crate::vm::{self, Start};

/// How long a helper may run.
pub const STREAM_TIMEOUT_SECS: u64 = 3600;
/// The helper's exit codes.
const EXIT_NO_SPACE: i32 = 28;
const EXIT_MISSING: i32 = 66;

#[derive(Clone, Debug, Default)]
pub struct PushOptions {
    /// `--exclude` patterns, read as lines of a root `.gitignore`.
    pub excludes: Vec<String>,
    /// Read no `.gitignore`.
    pub no_ignore: bool,
}

/// What a push did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PushSummary {
    pub dest: String,
    pub exec: u64,
    pub files: u64,
    pub dirs: u64,
    pub links: u64,
    pub bytes: u64,
    /// Paths the ignore rules left out. An ignored directory counts once.
    pub ignored: u64,
    /// Paths that could not be sent or were not written, on either side.
    pub skipped: u64,
    /// The host's own skipped paths, for a message.
    pub host_skipped: Vec<(PathBuf, &'static str)>,
    /// The tree was a git worktree, whose `.git` file was replaced with
    /// its repository. See `worktree.rs`.
    pub worktree: bool,
}

/// Where a push of `dir` lands when no destination is named:
/// `~/<name of dir>`, in the home of the user commands run as, which is
/// `/home/user` in enclo's image. The sandbox's helper expands the `~`.
pub fn default_dest(dir: &Path) -> String {
    let name = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "push".to_owned());
    format!("~/{name}")
}

/// A path a push or a pull takes: absolute, or `~` or `~/...` for one in
/// the home of the user commands run as, which the sandbox's helper
/// expands.
pub fn check_transfer_path(path: &str, what: &str) -> Result<()> {
    if path == "~" || path.starts_with("~/") {
        return check_guest_path(&format!("/{}", &path[1..]), what);
    }
    check_guest_path(path, what).map_err(|_| {
        coded(
            Code::InvalidArgument,
            format!("{what} must be an absolute path in the sandbox, or one under ~, got {path:?}"),
        )
    })
}

/// An absolute path in the sandbox.
pub fn check_guest_path(path: &str, what: &str) -> Result<()> {
    if !path.starts_with('/') {
        return Err(coded(
            Code::InvalidArgument,
            format!("{what} must be an absolute path in the sandbox, got {path:?}"),
        ));
    }
    if path.contains('\0') {
        return Err(coded(
            Code::InvalidArgument,
            format!("{what} holds a NUL byte"),
        ));
    }
    Ok(())
}

/// Sends the contents of the host directory `dir` to `dest` in the
/// sandbox, booting it when it is stopped. `deadline` bounds the wait for
/// the sandbox, not the copy. `on_start` is told the exec's number as soon
/// as there is one, before the copy.
#[allow(clippy::too_many_arguments)]
pub fn push(
    home: &Home,
    dist: &Dist,
    id: &SandboxId,
    dir: &Path,
    dest: Option<&str>,
    options: &PushOptions,
    deadline: Instant,
    on_start: &mut dyn FnMut(u64),
) -> Result<PushSummary> {
    let dir = fs::canonicalize(dir)
        .map_err(|e| coded(Code::NotFound, format!("{}: {e}", dir.display())))?;
    if !dir.is_dir() {
        return Err(coded(
            Code::InvalidArgument,
            format!("{} is not a directory", dir.display()),
        ));
    }
    let dest = dest.map_or_else(|| default_dest(&dir), str::to_owned);
    check_transfer_path(&dest, "the destination")?;
    let mut rules = Rules::new(&dir, &options.excludes, options.no_ignore);
    let (exec, mut conn) = start(home, dist, id, "tar-in", &dest, deadline)?;
    on_start(exec);

    // The tree goes in data frames. A failure to send means the helper is
    // over, and its exit says why.
    let packed = {
        let mut writer = enclo_tar::Writer::new(Frames::new(&mut conn));
        pack_tree(&dir, &mut rules, &mut writer).and_then(|summary| {
            // `finish` flushes the frames writer too.
            writer.finish()?;
            Ok(summary)
        })
    };
    let packed = match packed {
        Ok(summary) => {
            let _ = conn.send_data(&[]);
            Some(summary)
        }
        Err(enclo_tar::Error::Io(e)) if is_gone(&e) => None,
        Err(e) => {
            drop(conn);
            return Err(anyhow::Error::new(e))
                .with_context(|| format!("reading {}", dir.display()));
        }
    };
    let result = finish(home, id, exec, &mut conn, None)?;
    let told = ended(home, id, &result, "the push", &dest)?;
    let packed = packed.ok_or_else(|| {
        coded(
            Code::Unavailable,
            format!("the push to {dest} in sandbox {id} was cut short"),
        )
    })?;
    Ok(PushSummary {
        dest: told.path.clone().unwrap_or(dest),
        exec,
        files: told.files,
        dirs: told.dirs,
        links: told.links,
        bytes: told.bytes,
        ignored: packed.ignored,
        skipped: told.skipped + packed.skipped.len() as u64,
        host_skipped: packed.skipped,
        worktree: packed.worktree,
    })
}

/// What [`pack_tree`] put in the archive.
pub(crate) struct Tree {
    pub ignored: u64,
    pub skipped: Vec<(PathBuf, &'static str)>,
    pub worktree: bool,
}

/// Writes the tree under `dir` to `writer`, less what `rules` leave out.
/// A git worktree's `.git` file goes as its repository instead.
fn pack_tree<W: Write>(
    dir: &Path,
    rules: &mut Rules,
    writer: &mut enclo_tar::Writer<W>,
) -> Result<Tree, enclo_tar::Error> {
    let git = Path::new(".git");
    // An `--exclude` of `.git`, or of `.git/`, which the repository will be,
    // leaves the repository out too.
    let worktree = if rules.is_ignored(git, false) || rules.is_ignored(git, true) {
        None
    } else {
        crate::worktree::of(dir)
    };
    let summary = enclo_tar::pack(
        dir,
        &mut |path, is_dir| !(worktree.is_some() && path == git) && !rules.is_ignored(path, is_dir),
        false,
        writer,
    )?;
    let mut tree = Tree {
        ignored: summary.ignored,
        skipped: summary.skipped,
        worktree: false,
    };
    if let Some(worktree) = &worktree {
        let repo = crate::worktree::pack(
            worktree,
            &mut |path, is_dir| !rules.is_ignored(path, is_dir),
            writer,
        )?;
        tree.skipped.extend(repo.skipped);
        // The `.git` file that was left out is not one the rules left out.
        tree.ignored = tree.ignored.saturating_sub(1);
        tree.worktree = true;
    }
    Ok(tree)
}

/// What packing a host directory left out, for a [`PushSummary`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Packed {
    pub ignored: u64,
    pub skipped: Vec<(PathBuf, &'static str)>,
    /// A git worktree's `.git` file went as its repository.
    pub worktree: bool,
}

/// The host's half of a push: writes the host directory `dir` to `sink` as
/// a tar stream, leaving out what the ignore rules do. The destination
/// does not come into it.
pub fn pack(dir: &Path, options: &PushOptions, sink: &mut dyn Write) -> Result<Packed> {
    let dir = fs::canonicalize(dir)
        .map_err(|e| coded(Code::NotFound, format!("{}: {e}", dir.display())))?;
    if !dir.is_dir() {
        return Err(coded(
            Code::InvalidArgument,
            format!("{} is not a directory", dir.display()),
        ));
    }
    let mut rules = Rules::new(&dir, &options.excludes, options.no_ignore);
    let mut writer = enclo_tar::Writer::new(sink);
    let summary = pack_tree(&dir, &mut rules, &mut writer)
        .and_then(|summary| {
            writer.finish()?;
            Ok(summary)
        })
        .map_err(anyhow::Error::new)
        .with_context(|| format!("sending {}", dir.display()))?;
    Ok(Packed {
        ignored: summary.ignored,
        skipped: summary.skipped,
        worktree: summary.worktree,
    })
}

/// The sandbox's half of a push: unpacks the tar stream `source` under
/// `dest`, booting the sandbox when it is stopped. `on_start` is told the
/// exec's number before the copy. A `source` that fails before its end
/// leaves the helper with a stream cut short, which it refuses, so only
/// whole files land.
pub fn tar_in(
    home: &Home,
    dist: &Dist,
    id: &SandboxId,
    dest: &str,
    deadline: Instant,
    on_start: &mut dyn FnMut(u64),
    source: &mut dyn Read,
) -> Result<(u64, Told)> {
    check_transfer_path(dest, "the destination")?;
    let (exec, mut conn) = start(home, dist, id, "tar-in", dest, deadline)?;
    on_start(exec);
    let copied = {
        let mut frames = Frames::new(&mut conn);
        io::copy(source, &mut frames).and_then(|_| frames.flush())
    };
    let cut = match copied {
        Ok(()) => {
            let _ = conn.send_data(&[]);
            false
        }
        Err(e) if is_gone(&e) => true,
        Err(e) => {
            // Dropping the connection without the end of stdin ends the
            // helper with what it has, which is only whole files.
            drop(conn);
            return Err(coded(
                Code::Unavailable,
                format!("the stream to {dest} in sandbox {id} was cut short: {e}"),
            ));
        }
    };
    let result = finish(home, id, exec, &mut conn, None)?;
    let told = ended(home, id, &result, "the push", dest)?;
    if cut {
        return Err(coded(
            Code::Unavailable,
            format!("the push to {dest} in sandbox {id} was cut short"),
        ));
    }
    Ok((exec, told))
}

/// Starts a helper with one argument, booting the sandbox when it is
/// stopped. Returns the exec's number and the connection its stream is on.
pub(crate) fn start(
    home: &Home,
    dist: &Dist,
    id: &SandboxId,
    helper: &str,
    arg: &str,
    deadline: Instant,
) -> Result<(u64, Conn)> {
    let request = Request::Stream(StreamRequest {
        helper: Some(helper.to_owned()),
        args: vec![arg.to_owned()],
        argv: None,
        timeout_secs: Some(STREAM_TIMEOUT_SECS),
    });
    let called = vm::call(home, id, &request, Start::IfStopped(dist), deadline)?
        .expect("a call that may boot always reaches a supervisor");
    let reply: StreamReply = serde_json::from_value(called.reply)
        .with_context(|| format!("reading the reply of sandbox {id}'s supervisor"))?;
    Ok((reply.exec, called.conn))
}

/// Whether a write failed because the other side is gone.
pub(crate) fn is_gone(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof
    )
}

/// Reads the connection to the exec's exit, dropping any data before it,
/// or the data after `json` when the exit already came. When the
/// connection ends without one, the exec's result file says how it ended.
pub fn finish(
    home: &Home,
    id: &SandboxId,
    exec: u64,
    conn: &mut Conn,
    json: Option<serde_json::Value>,
) -> Result<ExecResult> {
    let mut json = json;
    loop {
        if let Some(value) = json.take() {
            if let Ok(Event::Exit { result }) = serde_json::from_value::<Event>(value) {
                return Ok(result);
            }
            continue;
        }
        match conn.next_frame(None) {
            Ok(Some(Frame::Json(value))) => json = Some(value),
            Ok(Some(Frame::Data { .. })) => {}
            Ok(None) | Ok(Some(Frame::Eof)) | Err(_) => break,
        }
    }
    crate::exec::wait(
        home,
        id,
        exec,
        Some(Instant::now() + std::time::Duration::from_secs(30)),
    )?
    .ok_or_else(|| {
        coded(
            Code::Unavailable,
            format!("exec {exec} in sandbox {id} did not end"),
        )
    })
}

/// The helper's own count, from the last line of its stderr.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Told {
    pub files: u64,
    pub dirs: u64,
    pub links: u64,
    pub bytes: u64,
    pub skipped: u64,
    /// The path the helper used, with `~` expanded. An agent older than
    /// that leaves it out.
    #[serde(default)]
    pub path: Option<String>,
}

/// Turns a helper's result into its count, or into an error that says what
/// went wrong in the sandbox. `what` is "the push" or "the pull".
pub fn ended(
    home: &Home,
    id: &SandboxId,
    result: &ExecResult,
    what: &str,
    path: &str,
) -> Result<Told> {
    let stderr = home.sandbox(id).exec(result.exec).stderr();
    let (told, said) = read_stderr(&stderr);
    if result.status == enclo_ctl::Status::Exited && result.exit_code == 0 {
        return told.ok_or_else(|| {
            coded(
                Code::Internal,
                format!("{what} ended without the count the sandbox's helper prints"),
            )
        });
    }
    let said = if said.is_empty() {
        String::new()
    } else {
        format!(". The sandbox said: {said}")
    };
    let (code, why) = match (result.status, result.exit_code) {
        (enclo_ctl::Status::Exited, EXIT_NO_SPACE) => (
            Code::InsufficientStorage,
            "the sandbox's disk is full".to_owned(),
        ),
        (enclo_ctl::Status::Exited, EXIT_MISSING) => (
            Code::NotFound,
            format!("{path} does not exist in sandbox {id}"),
        ),
        (enclo_ctl::Status::TimedOut, _) => (
            Code::Unavailable,
            format!("it took longer than {STREAM_TIMEOUT_SECS}s"),
        ),
        (enclo_ctl::Status::Exited, code) => (Code::Internal, format!("exit code {code}")),
        _ => (
            Code::Unavailable,
            result
                .error
                .clone()
                .unwrap_or_else(|| "the sandbox went down".to_owned()),
        ),
    };
    Err(coded(code, format!("{what} of {path} failed: {why}{said}")))
}

/// The helper's count from the last line of its stderr, and up to three
/// other lines it wrote, cleaned of control characters. Both are untrusted.
fn read_stderr(path: &Path) -> (Option<Told>, String) {
    let Ok(window) = output::read_window(path, 0, 16 * 1024) else {
        return (None, String::new());
    };
    let bytes = if window.omitted > 0 {
        window.tail
    } else {
        window.head
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let told = lines
        .last()
        .and_then(|last| serde_json::from_str::<Told>(last.trim()).ok());
    let others: Vec<String> = lines[..lines.len() - usize::from(told.is_some())]
        .iter()
        .rev()
        .take(3)
        .rev()
        .map(|line| {
            line.trim_start_matches("enclo-agent fs: ")
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect()
        })
        .collect();
    (told, others.join("; "))
}

/// A writer that sends what it is given as stdin data frames of a stream,
/// in pieces as large as a frame takes.
pub(crate) struct Frames<'a> {
    conn: &'a mut Conn,
    buffer: Vec<u8>,
}

impl<'a> Frames<'a> {
    pub(crate) fn new(conn: &'a mut Conn) -> Frames<'a> {
        Frames {
            conn,
            buffer: Vec::with_capacity(enclo_ctl::DATA_CHUNK),
        }
    }
}

impl Write for Frames<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let room = enclo_ctl::DATA_CHUNK - self.buffer.len();
        let n = room.min(bytes.len());
        self.buffer.extend_from_slice(&bytes[..n]);
        if self.buffer.len() == enclo_ctl::DATA_CHUNK {
            self.flush()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            self.conn.send_data(&self.buffer)?;
            self.buffer.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};

    #[test]
    fn the_default_destination_is_in_the_users_home() {
        assert_eq!(default_dest(Path::new("/home/me/project")), "~/project");
        assert!(check_transfer_path("~/project", "it").is_ok());
        assert!(check_transfer_path("~", "it").is_ok());
        assert!(check_transfer_path("~other/x", "it").is_err());
        assert!(check_transfer_path("project", "it").is_err());
        assert!(check_transfer_path("~/a\0b", "it").is_err());
        assert!(check_guest_path("~/project", "it").is_err());
        assert!(check_guest_path("relative", "x").is_err());
        assert!(check_guest_path("/a\0b", "x").is_err());
        assert!(check_guest_path("/srv/app", "x").is_ok());
    }

    #[test]
    fn a_tree_is_packed_without_what_is_ignored_and_with_git() {
        let root = std::env::temp_dir().join(format!("enclo-push-pack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, content) in [
            (".gitignore", "target/\n*.log\n"),
            ("src/main.rs", "fn main() {}\n"),
            ("target/debug/big", "x"),
            ("run.log", "log"),
            (".git/HEAD", "ref: refs/heads/main\n"),
            ("sub/.gitignore", "!keep.log\n"),
            ("sub/keep.log", "kept"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let mut rules = Rules::new(&root, &[], false);
        let mut writer = enclo_tar::Writer::new(Vec::new());
        let summary = enclo_tar::pack(
            &root,
            &mut |path, is_dir| !rules.is_ignored(path, is_dir),
            false,
            &mut writer,
        )
        .unwrap();
        let bytes = writer.finish().unwrap();
        let mut reader = enclo_tar::Reader::new(Cursor::new(bytes));
        let mut names = Vec::new();
        while let Some(entry) = reader.next().unwrap() {
            let mut data = Vec::new();
            reader.data().read_to_end(&mut data).unwrap();
            names.push(String::from_utf8(entry.path).unwrap());
        }
        assert_eq!(
            names,
            [
                ".",
                ".git",
                ".git/HEAD",
                ".gitignore",
                "src",
                "src/main.rs",
                "sub",
                "sub/.gitignore",
                "sub/keep.log"
            ]
        );
        assert_eq!(summary.ignored, 2);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_worktree_goes_with_its_repository_in_place_of_its_gitfile() {
        let top = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("enclo-push-worktree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        let common = top.join("repo/.git");
        let own = common.join("worktrees/wt");
        let wt = top.join("wt");
        for (path, content) in [
            (common.join("HEAD"), "ref: refs/heads/main\n".to_owned()),
            (common.join("config"), "[core]\n\tbare = true\n".to_owned()),
            (common.join("objects/ab/cd"), "object".to_owned()),
            (common.join("info/exclude"), "secret\n".to_owned()),
            (own.join("HEAD"), "ref: refs/heads/feature\n".to_owned()),
            (own.join("commondir"), "../..\n".to_owned()),
            (
                own.join("gitdir"),
                format!("{}\n", wt.join(".git").display()),
            ),
            (wt.join(".git"), format!("gitdir: {}\n", own.display())),
            (wt.join("main.rs"), "fn main() {}".to_owned()),
            (wt.join("secret"), "left out by info/exclude".to_owned()),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let entries = |excludes: &[&str]| {
            let options = PushOptions {
                excludes: excludes.iter().map(|e| e.to_string()).collect(),
                no_ignore: false,
            };
            let mut bytes = Vec::new();
            let packed = pack(&wt, &options, &mut bytes).unwrap();
            let mut reader = enclo_tar::Reader::new(Cursor::new(bytes));
            let mut files = std::collections::BTreeMap::new();
            while let Some(entry) = reader.next().unwrap() {
                let mut data = Vec::new();
                reader.data().read_to_end(&mut data).unwrap();
                let kind = if entry.kind == enclo_tar::Kind::Dir {
                    "dir"
                } else {
                    ""
                };
                let text = if kind.is_empty() {
                    String::from_utf8(data).unwrap()
                } else {
                    kind.to_owned()
                };
                files.insert(String::from_utf8(entry.path).unwrap(), text);
            }
            (packed, files)
        };

        let (packed, files) = entries(&[]);
        assert!(packed.worktree);
        assert_eq!(files[".git"], "dir");
        assert_eq!(files[".git/HEAD"], "ref: refs/heads/feature\n");
        assert_eq!(files[".git/objects/ab/cd"], "object");
        assert_eq!(files[".git/config"], "[core]\n\tbare = false\n");
        assert_eq!(files["main.rs"], "fn main() {}");
        assert!(
            !files.contains_key("secret"),
            "the repository's info/exclude was not read"
        );
        assert_eq!(packed.ignored, 1);

        // What is excluded of it stays out, credentials in its config say.
        let (packed, files) = entries(&[".git/config"]);
        assert!(packed.worktree);
        assert!(!files.contains_key(".git/config"));
        assert_eq!(files[".git/HEAD"], "ref: refs/heads/feature\n");

        // Leaving .git out leaves the repository out. `.git/` matches only
        // a directory, so the gitfile itself still goes, as it is.
        for exclude in [".git", ".git/", "/.git/"] {
            let (packed, files) = entries(&[exclude]);
            assert!(!packed.worktree, "{exclude}");
            assert!(
                !files.keys().any(|path| path.starts_with(".git/")),
                "{exclude}"
            );
        }
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn the_helpers_count_is_read_strictly() {
        let dir = std::env::temp_dir().join(format!("enclo-push-told-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stderr");
        fs::write(
            &path,
            "enclo-agent fs: skipped a: it is a hard link\n\
             {\"files\":2,\"dirs\":1,\"links\":0,\"bytes\":10,\"skipped\":1}\n",
        )
        .unwrap();
        let (told, said) = read_stderr(&path);
        assert_eq!(
            told,
            Some(Told {
                files: 2,
                dirs: 1,
                links: 0,
                bytes: 10,
                skipped: 1,
                path: None,
            })
        );
        assert_eq!(said, "skipped a: it is a hard link");
        // The path the helper used, from an agent that names it.
        fs::write(
            &path,
            "{\"files\":1,\"dirs\":0,\"links\":0,\"bytes\":3,\"skipped\":0,\
             \"path\":\"/home/user/a \\\"b\\\"\"}\n",
        )
        .unwrap();
        let (told, _) = read_stderr(&path);
        assert_eq!(told.unwrap().path.as_deref(), Some("/home/user/a \"b\""));
        // Anything else in the last line is not a count.
        fs::write(
            &path,
            "{\"files\":2,\"dirs\":1,\"links\":0,\"bytes\":10,\"skipped\":1,\"x\":1}\n",
        )
        .unwrap();
        assert_eq!(read_stderr(&path).0, None);
        fs::write(&path, "\u{1b}[31mred\u{7}\n").unwrap();
        assert_eq!(read_stderr(&path), (None, "[31mred".to_owned()));
        fs::remove_dir_all(&dir).unwrap();
    }
}
