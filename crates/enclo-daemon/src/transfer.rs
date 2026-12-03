//! Moving a file into a sandbox and out of it, with nothing but commands.
//!
//! The tools have no stdin for a command and no file transfer. So a file is
//! written by several commands run in order, each of which appends base64
//! chunks it was given as arguments, and it is read by a command that
//! prints the file's size and its first bytes as base64.
//!
//! The shell text of those commands is fixed. The path and the content only
//! ever travel as separate arguments, `$1` and onwards, so nothing a model
//! sends is parsed by a shell: quotes, dollar signs, backslashes and line
//! breaks in a path or in the content mean nothing to it.
//!
//! This file builds the requests and reads the replies. It starts nothing:
//! the MCP server hands the request to `exec::start`. And it trusts nothing
//! that comes back. A reply is output of a guest, so its size is bounded by
//! the caller, it is parsed strictly, and it is only ever turned into bytes
//! and a number.

use anyhow::{Result, anyhow, bail};

use crate::base64;
use crate::exec::{CommandSpec, MAX_ARG_BYTES, MAX_COMMAND_BYTES, Request};

/// The most `write_file` takes.
pub const MAX_WRITE_BYTES: usize = 5 * 1024 * 1024;
/// How much `read_file` returns when it is not told.
pub const DEFAULT_READ_BYTES: u64 = 256 * 1024;
/// The most `read_file` can be asked for.
pub const MAX_READ_BYTES: u64 = 5 * 1024 * 1024;
/// The longest path either takes, which is Linux's own limit.
pub const MAX_PATH_BYTES: usize = 4095;

/// How many bytes of the file one argument carries. As base64 that is
/// 128,000 characters, under the kernel's limit of 128 KiB for one argument.
/// A multiple of three, so every chunk but the last encodes without padding.
pub const CHUNK_BYTES: usize = 96_000;
/// How many chunks one command carries. With the path and the script they
/// stay under what fits in one frame of the agent protocol.
pub const CHUNKS_PER_COMMAND: usize = 7;

// The limits above are only right together with the ones in `exec.rs`.
const _: () = assert!(base64::encoded_len(CHUNK_BYTES) <= MAX_ARG_BYTES);
const _: () = assert!(
    (base64::encoded_len(CHUNK_BYTES) + 8) * CHUNKS_PER_COMMAND + MAX_PATH_BYTES + 1024
        <= MAX_COMMAND_BYTES
);

/// How long each command of a transfer may take. They do little, and the
/// caller stops the whole transfer long before these add up.
const COMMAND_TIMEOUT_SECS: u64 = 30;

/// Exit statuses of the read script that say why there is nothing to read.
const EXIT_MISSING: i32 = 66;
const EXIT_NOT_A_FILE: i32 = 67;
const EXIT_UNREADABLE: i32 = 68;

/// Makes the parent directories and empties the file. `$1` is the path.
///
/// The directory is cut from the path by the shell itself. `$(dirname ...)`
/// would do the same, except that a command substitution drops the line
/// breaks at the end of what it captures, and a directory's name may end in
/// one. A path is absolute and never ends in a slash, so what is left of its
/// last slash is the directory, or nothing when that is the root.
const PREPARE_SCRIPT: &str = r#"d=${1%/*}; mkdir -p "${d:-/}" && : > "$1""#;
/// Appends each chunk, decoded. `$1` is the path, the rest are chunks.
const APPEND_SCRIPT: &str =
    r#"p=$1; shift; for c; do printf %s "$c" | base64 -d >> "$p" || exit 1; done"#;
/// Prints the size of the file, for the host to compare. `$1` is the path.
const SIZE_SCRIPT: &str = r#"wc -c < "$1""#;
/// Prints the size and then the first `$2` bytes as base64. `$1` is the path.
///
/// The size comes from `stat`, which reads no data. Counting the bytes would
/// read the whole file to return a few of them: for a large file, a sparse
/// one or `/proc/kcore`, that takes until the command's timeout, and the
/// call that waits for it gives up long before. `-L` measures the file a
/// link points at, which is the one `head` reads.
///
/// Commands run as the image's user, which may not read every file, so a
/// file it cannot read says so instead of seeming empty.
const READ_SCRIPT: &str = r#"[ -e "$1" ] || exit 66; [ -f "$1" ] || exit 67; [ -r "$1" ] || exit 68; stat -L -c %s "$1" || exit 1; head -c "$2" "$1" | base64 -w 0"#;

/// Checks a path for a file in a sandbox. It must be absolute, because a
/// model that names a relative path has a working directory in mind that
/// these tools do not have.
pub fn check_path(path: &str) -> Result<()> {
    if !path.starts_with('/') {
        bail!("`path` must be absolute in the sandbox, such as /root/notes.txt, got {path:?}");
    }
    if path.ends_with('/') {
        bail!("`path` must name a file, and {path:?} ends with a slash");
    }
    if path.contains('\0') {
        bail!("`path` cannot hold a NUL byte");
    }
    if path.len() > MAX_PATH_BYTES {
        bail!(
            "`path` is {} bytes, and a path is at most {MAX_PATH_BYTES}",
            path.len()
        );
    }
    Ok(())
}

/// Cuts content into base64 chunks, each small enough to be one argument.
pub fn chunks(content: &[u8]) -> Vec<String> {
    content.chunks(CHUNK_BYTES).map(base64::encode).collect()
}

/// The opposite of [`chunks`]: what the guest's `base64 -d` makes of them,
/// appended in order.
pub fn join(chunks: &[String]) -> Result<Vec<u8>> {
    let mut content = Vec::new();
    for chunk in chunks {
        content.extend(base64::decode(chunk.as_bytes())?);
    }
    Ok(content)
}

/// One command of a transfer: a fixed script, with everything that varies
/// passed as arguments after it.
fn script(text: &str, arguments: Vec<String>) -> CommandSpec {
    // The word after the script is `$0`, the name the shell reports errors
    // under. The arguments start at `$1`.
    let mut argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        text.to_owned(),
        "sh".to_owned(),
    ];
    argv.extend(arguments);
    let mut command = CommandSpec::argv(argv);
    // The root always exists. The default directory may have been deleted.
    command.cwd = "/".to_owned();
    command.timeout_secs = COMMAND_TIMEOUT_SECS;
    command
}

/// The request that writes `content` to `path`: empty the file, append the
/// chunks, print the size. The commands run in order, and one that fails
/// keeps the rest from running.
pub fn write_request(path: &str, content: &[u8]) -> Result<Request> {
    check_path(path)?;
    if content.len() > MAX_WRITE_BYTES {
        bail!(
            "`content` is {} bytes and write_file takes at most {MAX_WRITE_BYTES}. Write the \
             file in parts and join them with run, or fetch it from inside the sandbox",
            content.len()
        );
    }
    let mut commands = vec![script(PREPARE_SCRIPT, vec![path.to_owned()])];
    for group in chunks(content).chunks(CHUNKS_PER_COMMAND) {
        let mut arguments = vec![path.to_owned()];
        arguments.extend_from_slice(group);
        commands.push(script(APPEND_SCRIPT, arguments));
    }
    commands.push(script(SIZE_SCRIPT, vec![path.to_owned()]));
    let mut request = Request::all(commands);
    // Only the size is expected back, and an error message at worst.
    request.output_limit_bytes = 64 * 1024;
    request.check()?;
    Ok(request)
}

/// Reads the size the last command of a write printed.
pub fn written_size(stdout: &[u8]) -> Result<u64> {
    parse_size(stdout.trim_ascii())
        .ok_or_else(|| anyhow!("the sandbox did not report the size of the file it wrote"))
}

/// The request that reads the first `max_bytes` of the file at `path`.
pub fn read_request(path: &str, max_bytes: u64) -> Result<Request> {
    check_path(path)?;
    if max_bytes == 0 || max_bytes > MAX_READ_BYTES {
        bail!("`max_bytes` must be between 1 and {MAX_READ_BYTES}, got {max_bytes}");
    }
    let mut request = Request::one(script(
        READ_SCRIPT,
        vec![path.to_owned(), max_bytes.to_string()],
    ));
    request.output_limit_bytes = reply_limit(max_bytes) as u64;
    request.check()?;
    Ok(request)
}

/// The most a well-behaved read prints for `max_bytes`: the size on a line,
/// the base64, and some room for line breaks from a `base64` that makes them.
pub fn reply_limit(max_bytes: u64) -> usize {
    let coded = base64::encoded_len(max_bytes as usize);
    64 + coded + coded / 60
}

/// What a read found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileContent {
    /// The size of the whole file.
    pub size: u64,
    /// Its first bytes, at most as many as were asked for.
    pub bytes: Vec<u8>,
}

/// Why a read found nothing to read, when the read script's exit status is
/// one it uses to say so. `sandbox` is the id of the sandbox, for the
/// sentence.
pub fn read_failure(exit_code: i32, path: &str, sandbox: &str) -> Option<String> {
    match exit_code {
        EXIT_MISSING => Some(format!("{path} does not exist in sandbox {sandbox}")),
        EXIT_NOT_A_FILE => Some(format!(
            "{path} in sandbox {sandbox} is not a regular file. List a directory with run and ls"
        )),
        EXIT_UNREADABLE => Some(format!(
            "{path} in sandbox {sandbox}: Permission denied. Commands run as `user`; read it \
             with run and `sudo cat`"
        )),
        _ => None,
    }
}

/// Reads the reply of a read: a decimal size, a line break, base64.
pub fn parse_read(stdout: &[u8], max_bytes: u64) -> Result<FileContent> {
    let malformed = || anyhow!("the sandbox's reply to the read is not what the read prints");
    let (first, rest) = stdout
        .iter()
        .position(|&b| b == b'\n')
        .map(|at| (&stdout[..at], &stdout[at + 1..]))
        .ok_or_else(malformed)?;
    let size = parse_size(first.trim_ascii()).ok_or_else(malformed)?;
    let bytes = base64::decode(rest).map_err(|err| anyhow!("{}: {err}", malformed()))?;
    if bytes.len() as u64 > max_bytes {
        bail!(
            "the sandbox returned {} bytes of the file and {max_bytes} were asked for",
            bytes.len()
        );
    }
    Ok(FileContent { size, bytes })
}

/// A size as `wc -c` prints it: digits only, and few enough to be a size.
fn parse_size(text: &[u8]) -> Option<u64> {
    if text.is_empty() || text.len() > 19 || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

#[cfg(any(test, feature = "testing"))]
pub mod guest {
    //! A stand-in for the guest's side of a transfer, for tests: it does to
    //! a map of files what the scripts above do to a disk.

    use std::collections::BTreeMap;

    use super::*;

    /// Runs one command of a transfer. Returns its exit status and stdout,
    /// or `None` when the command is not one of this file's scripts.
    pub fn run(files: &mut BTreeMap<String, Vec<u8>>, argv: &[String]) -> Option<(i32, Vec<u8>)> {
        let [sh, dash_c, text, name, path, rest @ ..] = argv else {
            return None;
        };
        if (sh.as_str(), dash_c.as_str(), name.as_str()) != ("sh", "-c", "sh") {
            return None;
        }
        Some(match text.as_str() {
            PREPARE_SCRIPT => {
                files.insert(path.clone(), Vec::new());
                (0, Vec::new())
            }
            APPEND_SCRIPT => {
                for chunk in rest {
                    let Ok(bytes) = base64::decode(chunk.as_bytes()) else {
                        return Some((1, Vec::new()));
                    };
                    files.get_mut(path)?.extend(bytes);
                }
                (0, Vec::new())
            }
            SIZE_SCRIPT => (0, format!("{}\n", files.get(path)?.len()).into_bytes()),
            READ_SCRIPT => {
                let Some(content) = files.get(path) else {
                    return Some((EXIT_MISSING, Vec::new()));
                };
                let max: usize = rest.first()?.parse().ok()?;
                let head = &content[..content.len().min(max)];
                let reply = format!("{}\n{}", content.len(), base64::encode(head));
                (0, reply.into_bytes())
            }
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// Text with everything a shell would trip over, were it ever shown one.
    const AWKWARD: &str = "say \"hi\" and 'bye'\n$HOME `id` $(reboot) \\n \\\\ ; & | > <\n\
                           caf\u{e9} \u{65e5}\u{672c}\u{8a9e} \u{1f980}\r\n\ttab\0nul\n";

    fn content(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 + i / 251) as u8).collect()
    }

    #[test]
    fn content_is_cut_into_chunks_that_join_back_exactly() {
        for len in [
            0,
            1,
            2,
            3,
            CHUNK_BYTES - 1,
            CHUNK_BYTES,
            CHUNK_BYTES + 1,
            3 * CHUNK_BYTES + 12_345,
            MAX_WRITE_BYTES,
        ] {
            let original = content(len);
            let chunks = chunks(&original);
            assert_eq!(chunks.len(), len.div_ceil(CHUNK_BYTES), "length {len}");
            for chunk in &chunks {
                assert!(chunk.len() <= MAX_ARG_BYTES);
                assert!(!chunk.contains('\0'));
            }
            // Every chunk but the last is whole, so it decodes on its own
            // without padding in the middle of the file.
            for chunk in chunks.iter().rev().skip(1) {
                assert_eq!(chunk.len(), base64::encoded_len(CHUNK_BYTES));
                assert!(!chunk.ends_with('='));
            }
            assert_eq!(join(&chunks).unwrap(), original, "length {len}");
        }
        assert_eq!(
            join(&chunks(AWKWARD.as_bytes())).unwrap(),
            AWKWARD.as_bytes()
        );
    }

    #[test]
    fn a_write_empties_the_file_appends_every_chunk_and_asks_for_the_size() {
        let original = content(16 * CHUNK_BYTES + 5);
        let request = write_request("/srv/app/data.bin", &original).unwrap();
        assert!(request.stop_on_failure);
        // 17 chunks, seven to a command, between the first and the last.
        assert_eq!(request.commands.len(), 1 + 3 + 1);
        assert_eq!(request.commands[0].argv[2], PREPARE_SCRIPT);
        assert_eq!(request.commands[4].argv[2], SIZE_SCRIPT);
        let mut carried = Vec::new();
        for command in &request.commands[1..4] {
            assert_eq!(
                command.argv[..5],
                ["sh", "-c", APPEND_SCRIPT, "sh", "/srv/app/data.bin"]
            );
            assert!(command.argv.len() - 5 <= CHUNKS_PER_COMMAND);
            carried.extend_from_slice(&command.argv[5..]);
        }
        assert_eq!(join(&carried).unwrap(), original);
        for command in &request.commands {
            assert_eq!(command.cwd, "/");
        }

        // Nothing to append: the file is emptied and measured.
        let empty = write_request("/root/empty", b"").unwrap();
        assert_eq!(empty.commands.len(), 2);
    }

    #[test]
    fn the_largest_write_passes_the_checks_of_a_request() {
        let request = write_request(&format!("/{}", "p".repeat(4000)), &content(MAX_WRITE_BYTES));
        let request = request.unwrap();
        assert_eq!(request.commands.len(), 1 + 8 + 1);
        assert!(request.check().is_ok());

        let err = write_request("/root/big", &content(MAX_WRITE_BYTES + 1)).unwrap_err();
        assert!(format!("{err:#}").contains("at most 5242880"), "{err:#}");
    }

    #[test]
    fn the_path_and_the_content_are_arguments_and_never_shell_text() {
        let path = "/root/it's a \"file\" $(rm -rf /);`x`\n.txt";
        let request = write_request(path, AWKWARD.as_bytes()).unwrap();
        for command in &request.commands {
            // The script is one of the fixed ones, whatever was asked for.
            assert!(
                [PREPARE_SCRIPT, APPEND_SCRIPT, SIZE_SCRIPT].contains(&command.argv[2].as_str())
            );
            assert_eq!(command.argv[4], path);
        }
        let read = read_request(path, 10).unwrap();
        assert_eq!(
            read.commands[0].argv,
            ["sh", "-c", READ_SCRIPT, "sh", path, "10"]
        );
    }

    // Unix paths and programs.
    #[cfg(unix)]
    #[test]
    fn the_scripts_measure_without_reading_and_cut_paths_without_losing_bytes() {
        // Reading a file to learn its size is what made 16 bytes of a
        // 100 GiB sparse file cost the whole timeout.
        assert!(!READ_SCRIPT.contains("wc "), "{READ_SCRIPT}");
        assert!(
            READ_SCRIPT.contains(r#"stat -L -c %s "$1""#),
            "{READ_SCRIPT}"
        );
        // A command substitution drops trailing line breaks, so a directory
        // whose name ends in one would be made under another name.
        assert!(!PREPARE_SCRIPT.contains("$("), "{PREPARE_SCRIPT}");
        assert!(!PREPARE_SCRIPT.contains('`'), "{PREPARE_SCRIPT}");

        // The scripts are plain POSIX shell, so the host's `sh` can show
        // what the prepare script does with such a path.
        let tmp = crate::testing::TempDir::new("transfer-prepare");
        for directory in ["dir\n", "plain", "two\n\n", " spaced out ", "a/b\n/c"] {
            let path = tmp.path().join(directory).join("file.txt");
            let status = std::process::Command::new("sh")
                .args(["-c", PREPARE_SCRIPT, "sh"])
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success(), "{directory:?}");
            assert!(path.is_file(), "{directory:?} was not made as named");
        }
        // And nothing was made under a name with the line break cut off.
        assert!(!tmp.path().join("dir").exists());
        assert!(!tmp.path().join("two").exists());
    }

    #[test]
    fn paths_that_cannot_name_a_file_are_refused() {
        assert!(check_path("/root/a b/c.txt").is_ok());
        for (path, why) in [
            ("notes.txt", "absolute"),
            ("", "absolute"),
            ("~/notes.txt", "absolute"),
            ("/root/dir/", "slash"),
            ("/", "slash"),
            ("/root/a\0b", "NUL"),
        ] {
            let err = format!("{:#}", check_path(path).unwrap_err());
            assert!(err.contains(why), "{path:?}: {err}");
        }
        let long = format!("/{}", "x".repeat(MAX_PATH_BYTES));
        assert!(format!("{:#}", check_path(&long).unwrap_err()).contains("at most 4095"));
        assert!(write_request("relative", b"x").is_err());
        assert!(read_request("relative", 10).is_err());
    }

    #[test]
    fn a_read_is_bounded_before_it_starts() {
        assert!(read_request("/etc/passwd", 0).is_err());
        assert!(read_request("/etc/passwd", MAX_READ_BYTES + 1).is_err());
        let request = read_request("/etc/passwd", MAX_READ_BYTES).unwrap();
        assert_eq!(
            request.output_limit_bytes,
            reply_limit(MAX_READ_BYTES) as u64
        );
        // Room for the base64 of every byte asked for, and not much more.
        let limit = reply_limit(300);
        assert!((400..600).contains(&limit), "{limit}");
    }

    #[test]
    fn a_reply_is_a_size_and_base64_and_nothing_else() {
        let reply = format!("  1234\n{}\n", base64::encode(b"hello"));
        let content = parse_read(reply.as_bytes(), 5).unwrap();
        assert_eq!(
            (content.size, content.bytes.as_slice()),
            (1234, &b"hello"[..])
        );
        // An empty file prints its size and no base64 at all.
        let content = parse_read(b"0\n", 10).unwrap();
        assert_eq!((content.size, content.bytes.len()), (0, 0));

        for hostile in [
            &b""[..],
            b"12",
            b"-1\naGk=",
            b"twelve\naGk=",
            b"99999999999999999999\naGk=",
            b"2\n$(reboot)",
            b"2\naGk",
        ] {
            assert!(parse_read(hostile, 100).is_err(), "{hostile:?}");
        }
        // More than was asked for is refused, not passed on.
        let err = parse_read(reply.as_bytes(), 4).unwrap_err();
        assert!(format!("{err:#}").contains("4 were asked for"), "{err:#}");

        assert_eq!(written_size(b"5242880\n").unwrap(), 5_242_880);
        assert!(written_size(b"").is_err());
        assert!(written_size(b"5 /root/x\n").is_err());
    }

    #[test]
    fn the_read_script_statuses_are_explained() {
        let why = |status| read_failure(status, "/x", "sb_abcdefgh");
        assert_eq!(why(66).unwrap(), "/x does not exist in sandbox sb_abcdefgh");
        assert!(
            why(67)
                .unwrap()
                .starts_with("/x in sandbox sb_abcdefgh is not a regular file")
        );
        assert!(why(68).unwrap().contains("Permission denied"));
        assert_eq!(why(1), None);
        assert_eq!(why(0), None);
    }

    #[test]
    fn the_stand_in_guest_round_trips_a_write_and_a_read() {
        let mut files = BTreeMap::new();
        let original = content(9 * CHUNK_BYTES + 77);
        let request = write_request("/data/blob", &original).unwrap();
        let mut last = Vec::new();
        for command in &request.commands {
            let (status, stdout) = guest::run(&mut files, &command.argv).unwrap();
            assert_eq!(status, 0);
            last = stdout;
        }
        assert_eq!(written_size(&last).unwrap(), original.len() as u64);
        assert_eq!(files["/data/blob"], original);

        let request = read_request("/data/blob", 1000).unwrap();
        let (status, stdout) = guest::run(&mut files, &request.commands[0].argv).unwrap();
        assert_eq!(status, 0);
        let read = parse_read(&stdout, 1000).unwrap();
        assert_eq!(read.size, original.len() as u64);
        assert_eq!(read.bytes, &original[..1000]);

        let request = read_request("/data/none", 1000).unwrap();
        let (status, _) = guest::run(&mut files, &request.commands[0].argv).unwrap();
        assert_eq!(
            read_failure(status, "/data/none", "sb_abcdefgh").unwrap(),
            "/data/none does not exist in sandbox sb_abcdefgh"
        );
    }
}
