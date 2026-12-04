//! A git worktree's `.git`, for `enclo push`.
//!
//! In a linked worktree, made by `git worktree add` and the default
//! checkout of many agent harnesses, `.git` is not a directory but a file:
//! `gitdir: /path/to/repo/.git/worktrees/NAME`. Copied as it is, that names
//! a path on the user's machine, and every git command in the sandbox
//! fails. So a push sends a whole repository in its place, as it would
//! send the `.git` directory of an ordinary checkout:
//!
//! - of the common directory the worktree's own one points at with its
//!   `commondir` file, only what every checkout shares: objects, refs,
//!   `packed-refs`, config, `info`, reflogs, `shallow` and submodules'
//!   `modules`. Not its `HEAD`, `index` or a merge in progress, which are
//!   the main checkout's, nor anything else in it, such as the checkouts a
//!   bare repository can hold;
//! - over that, the worktree's own files, such as `HEAD`, `index` and
//!   `logs/HEAD`, less the ones that tie it to the common directory.
//!
//! A repository whose refs are in a reftable keeps the shared and the
//! worktree's refs in two tables of one name, which do not merge into one
//! directory. Its `.git` file is copied as it is.
//!
//! A repository that is bare, as one with only linked worktrees often is,
//! has `bare = true` in its config, which would make git refuse the copy as
//! a checkout. The copy says `bare = false` instead.
//!
//! The gitfile is followed only when it is a linked worktree's, checked
//! both ways: the worktree's directory is an entry of its common
//! directory's `worktrees`, and holds a `gitdir` file naming this `.git`.
//! A `.git` file that points anywhere else, which a directory that is not a
//! checkout could hold to have some other directory or repository of the
//! user's sent along, is copied as the file it is. What the push leaves
//! out, `--exclude .git/config` say, is left out of the repository too, and
//! no symlink in it is read through.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use enclo_tar::{PackSummary, Writer};

/// The largest gitfile, `commondir` or `gitdir` file read.
const MAX_POINTER_BYTES: u64 = 4096;
/// The largest config rewritten. A larger one is sent as it is.
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// The files of a worktree's own directory that tie it to its common
/// directory and the checkout on the user's machine. Not sent.
const LINKS: [&str; 4] = ["commondir", "gitdir", "locked", "prunable"];

/// What of the common directory every checkout shares, by its first
/// component. Nothing else of it is sent.
const SHARED: [&str; 8] = [
    "objects",
    "refs",
    "packed-refs",
    "config",
    "info",
    "logs",
    "shallow",
    "modules",
];

/// Refs, and their reflogs, that are each checkout's own though they are
/// under `refs`: the main checkout's are in the common directory.
const PRIVATE_REFS: [&str; 6] = [
    "refs/bisect",
    "refs/worktree",
    "refs/rewritten",
    "logs/refs/bisect",
    "logs/refs/worktree",
    "logs/refs/rewritten",
];

/// Whether `path`, relative to the common directory, is shared.
fn is_shared(path: &Path) -> bool {
    let Some(first) = path.components().next() else {
        return false;
    };
    SHARED.iter().any(|name| first.as_os_str() == *name)
        && path != Path::new("logs/HEAD")
        && !PRIVATE_REFS.iter().any(|private| path.starts_with(private))
}

/// Where a linked worktree's git directories are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    /// The worktree's own: `<common>/worktrees/NAME`.
    pub git_dir: PathBuf,
    /// The repository's: objects, refs and config.
    pub common_dir: PathBuf,
}

/// The worktree `root` is a checkout of, when its `.git` is a linked
/// worktree's gitfile that links back to it. `None` for a `.git`
/// directory, no `.git`, or any other `.git` file.
pub fn of(root: &Path) -> Option<Worktree> {
    let gitfile = root.join(".git");
    if !fs::symlink_metadata(&gitfile).ok()?.is_file() {
        return None;
    }
    let pointer = read_small(&gitfile)?;
    let git_dir = resolve(root, pointer.strip_prefix("gitdir:")?.trim())?;
    let common = read_small(&git_dir.join("commondir"))?;
    let common_dir = resolve(&git_dir, common.trim())?;
    // The repository owns the worktree: a directory the pushed tree made
    // up for itself, naming some other repository, is not one of its.
    if git_dir.parent()? != common_dir.join("worktrees") {
        return None;
    }
    // The link back: the worktree's directory names this `.git`.
    let back = read_small(&git_dir.join("gitdir"))?;
    let back = resolve(&git_dir, back.trim())?;
    if back != fs::canonicalize(&gitfile).ok()? {
        return None;
    }
    if !common_dir.join("objects").is_dir() || !git_dir.join("HEAD").is_file() {
        return None;
    }
    if common_dir.join("reftable").exists() {
        return None;
    }
    Some(Worktree {
        git_dir,
        common_dir,
    })
}

/// The patterns of the repository's `info/exclude`, which a worktree's
/// checkout reads from the common directory.
pub fn exclude_file(root: &Path) -> PathBuf {
    match of(root) {
        Some(worktree) => worktree.common_dir.join("info/exclude"),
        None => root.join(".git/info/exclude"),
    }
}

/// Writes the repository of `worktree` to `out` as `.git`, a directory, as
/// the module says. `filter` is asked about each path as the archive names
/// it, `.git/config` say, and leaves out the ones it says no to.
pub fn pack<W: Write>(
    worktree: &Worktree,
    filter: &mut dyn FnMut(&Path, bool) -> bool,
    out: &mut Writer<W>,
) -> Result<PackSummary, enclo_tar::Error> {
    let git = Path::new(".git");
    let config = Path::new("config");
    // Rewritten when it can be read as a plain file. Otherwise, a symlink
    // or one too large say, the walk sends it as it is.
    let rewritten = if filter(&git.join(config), false) {
        config_for_checkout(&worktree.common_dir.join(config))
    } else {
        None
    };
    let mut summary = enclo_tar::pack_under(
        &worktree.common_dir,
        git,
        &mut |path, is_dir| {
            is_shared(path)
                && !(rewritten.is_some() && path == config)
                && filter(&git.join(path), is_dir)
        },
        false,
        out,
    )?;
    if let Some((text, mtime)) = &rewritten {
        out.file(
            b".git/config",
            0o644,
            *mtime,
            text.len() as u64,
            &mut text.as_bytes(),
        )?;
        summary.files += 1;
        summary.bytes += text.len() as u64;
    }
    let mine = enclo_tar::pack_under(
        &worktree.git_dir,
        git,
        &mut |path, is_dir| {
            !LINKS.iter().any(|link| path == Path::new(link)) && filter(&git.join(path), is_dir)
        },
        false,
        out,
    )?;
    summary.files += mine.files;
    summary.dirs += mine.dirs;
    summary.links += mine.links;
    summary.bytes += mine.bytes;
    summary.ignored += mine.ignored;
    summary.skipped.extend(mine.skipped);
    Ok(summary)
}

/// The repository's config as a checkout's, with its modification time:
/// `bare = true` in `[core]` made `bare = false`. `None` when it is not a
/// plain file, symlinks not followed, of at most `MAX_CONFIG_BYTES` of
/// UTF-8.
fn config_for_checkout(path: &Path) -> Option<(String, u64)> {
    let mut file = open_no_follow(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return None;
    }
    let mut text = String::new();
    Read::by_ref(&mut file)
        .take(MAX_CONFIG_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_secs());
    let mut core = false;
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            // `[core]`, in any case, and not a subsection of it.
            let name = trimmed
                .trim_start_matches('[')
                .split([']', ' ', '"'])
                .next();
            core = name.is_some_and(|name| name.eq_ignore_ascii_case("core"))
                && !trimmed.contains('"');
        } else if core
            && let Some((key, value)) = trimmed.split_once('=')
            && key.trim().eq_ignore_ascii_case("bare")
            && value.trim().eq_ignore_ascii_case("true")
        {
            let indent = &line[..line.len() - line.trim_start().len()];
            let end = if line.ends_with('\n') { "\n" } else { "" };
            out.push_str(&format!("{indent}bare = false{end}"));
            continue;
        }
        out.push_str(line);
    }
    Some((out, mtime))
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

/// Opens a reparse point as itself, which is then not a plain file.
#[cfg(windows)]
fn open_no_follow(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// A small file's text, or `None` when it is missing, large or not UTF-8.
fn read_small(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_POINTER_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

/// `path` as git reads one of its pointer files: relative to `base` when it
/// is not absolute. Canonical, so it can be compared.
fn resolve(base: &Path, path: &str) -> Option<PathBuf> {
    if path.is_empty() {
        return None;
    }
    let path = Path::new(path);
    let full = if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    };
    fs::canonicalize(full).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use enclo_tar::{Kind, Reader};
    use std::collections::BTreeMap;
    use std::io::Read;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "enclo-worktree-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A repository at `top/repo` with a worktree at `top/wt`, laid out as
    /// `git worktree add` lays them out.
    fn layout(top: &Path, bare: bool) -> (PathBuf, PathBuf) {
        let common = top.join("repo/.git");
        let wt = top.join("wt");
        write(&common.join("HEAD"), "ref: refs/heads/main\n");
        write(&common.join("index"), "main's index");
        write(&common.join("logs/HEAD"), "main's reflog\n");
        write(&common.join("refs/heads/main"), "1111\n");
        write(&common.join("refs/heads/feature"), "2222\n");
        write(&common.join("objects/ab/cdef"), "object");
        write(&common.join("info/exclude"), "secret\n");
        write(
            &common.join("config"),
            &format!(
                "[core]\n\trepositoryformatversion = 0\n\tbare = {bare}\n[remote \"origin\"]\n\tbare = true\n"
            ),
        );
        let own = common.join("worktrees/wt");
        write(&own.join("HEAD"), "ref: refs/heads/feature\n");
        write(&own.join("index"), "feature's index");
        write(&own.join("logs/HEAD"), "feature's reflog\n");
        write(&own.join("commondir"), "../..\n");
        write(
            &own.join("gitdir"),
            &format!("{}\n", wt.join(".git").display()),
        );
        write(&wt.join(".git"), &format!("gitdir: {}\n", own.display()));
        write(&wt.join("src.txt"), "code");
        (wt, common)
    }

    fn unpacked(worktree: &Worktree) -> BTreeMap<String, String> {
        let mut out = Writer::new(Vec::new());
        pack(worktree, &mut |_, _| true, &mut out).unwrap();
        let bytes = out.finish().unwrap();
        let mut reader = Reader::new(&bytes[..]);
        let mut files = BTreeMap::new();
        while let Some(entry) = reader.next().unwrap() {
            if entry.kind == Kind::File {
                let mut text = String::new();
                reader.data().read_to_string(&mut text).unwrap();
                // A later entry wins, as it does when unpacked.
                files.insert(String::from_utf8(entry.path).unwrap(), text);
            }
        }
        files
    }

    #[test]
    fn a_worktree_is_sent_as_a_whole_repository_on_its_own_branch() {
        let top = temp("whole");
        let (wt, common) = layout(&top, false);
        let worktree = of(&wt).expect("a worktree");
        assert_eq!(worktree.common_dir, common);
        let files = unpacked(&worktree);
        assert_eq!(files[".git/HEAD"], "ref: refs/heads/feature\n");
        assert_eq!(files[".git/index"], "feature's index");
        assert_eq!(files[".git/logs/HEAD"], "feature's reflog\n");
        assert_eq!(files[".git/refs/heads/main"], "1111\n");
        assert_eq!(files[".git/objects/ab/cdef"], "object");
        for gone in [".git/commondir", ".git/gitdir"] {
            assert!(!files.contains_key(gone), "{gone} was sent");
        }
        assert!(!files.keys().any(|path| path.starts_with(".git/worktrees")));
        assert!(files[".git/config"].contains("\tbare = false\n"));
        assert_eq!(exclude_file(&wt), common.join("info/exclude"));
    }

    #[test]
    fn a_bare_repository_is_sent_as_a_checkout() {
        let top = temp("bare");
        let (wt, _) = layout(&top, true);
        let files = unpacked(&of(&wt).unwrap());
        let config = &files[".git/config"];
        assert!(config.contains("[core]\n\trepositoryformatversion = 0\n\tbare = false\n"));
        // Only `[core]` is changed.
        assert!(
            config.ends_with("[remote \"origin\"]\n\tbare = true\n"),
            "{config}"
        );
    }

    #[test]
    fn only_what_checkouts_share_goes_from_the_common_directory() {
        let top = temp("shared-only");
        let (wt, common) = layout(&top, true);
        // The main checkout is merging, and a bare repository holds another
        // checkout of its own, with a secret in it.
        write(&common.join("MERGE_HEAD"), "3333\n");
        write(&common.join("refs/bisect/bad"), "4444\n");
        write(&common.join("main/.env"), "TOKEN=x\n");
        write(&common.join("hooks/pre-commit"), "#!/bin/sh\n");
        let files = unpacked(&of(&wt).unwrap());
        for gone in [
            ".git/MERGE_HEAD",
            ".git/refs/bisect/bad",
            ".git/main/.env",
            ".git/hooks/pre-commit",
        ] {
            assert!(!files.contains_key(gone), "{gone} was sent");
        }
        assert_eq!(files[".git/refs/heads/feature"], "2222\n");
    }

    #[test]
    fn a_reftable_repository_is_not_followed() {
        let top = temp("reftable");
        let (wt, common) = layout(&top, false);
        write(&common.join("reftable/tables.list"), "");
        assert!(of(&wt).is_none());
    }

    #[test]
    fn a_worktree_the_repository_does_not_own_is_not_followed() {
        let top = temp("not-owned");
        let (_, common) = layout(&top, false);
        // A tree that brings its own worktree directory, linked back to
        // it, and names the user's repository as its common directory.
        let tree = top.join("tree");
        let fake = tree.join("fake");
        write(&fake.join("HEAD"), "ref: refs/heads/main\n");
        write(&fake.join("commondir"), &format!("{}\n", common.display()));
        write(&fake.join("gitdir"), "../.git\n");
        write(&tree.join(".git"), "gitdir: fake\n");
        assert!(of(&tree).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_is_sent_as_the_link_and_not_read_through() {
        let top = temp("config-link");
        let (wt, common) = layout(&top, false);
        write(&top.join("private"), "[core]\n\tsecret = yes\n");
        fs::remove_file(common.join("config")).unwrap();
        std::os::unix::fs::symlink(top.join("private"), common.join("config")).unwrap();
        let worktree = of(&wt).unwrap();
        let mut out = Writer::new(Vec::new());
        pack(&worktree, &mut |_, _| true, &mut out).unwrap();
        let bytes = out.finish().unwrap();
        let mut reader = Reader::new(&bytes[..]);
        let mut config = None;
        while let Some(entry) = reader.next().unwrap() {
            if entry.path == b".git/config" {
                config = Some(entry.kind);
            }
            let mut sink = Vec::new();
            reader.data().read_to_end(&mut sink).unwrap();
        }
        assert_eq!(config, Some(Kind::Symlink));
    }

    #[test]
    fn what_the_filter_refuses_is_not_sent() {
        let top = temp("filtered");
        let (wt, _) = layout(&top, false);
        let worktree = of(&wt).unwrap();
        let mut out = Writer::new(Vec::new());
        pack(
            &worktree,
            &mut |path, _| path != Path::new(".git/config") && path != Path::new(".git/index"),
            &mut out,
        )
        .unwrap();
        let bytes = out.finish().unwrap();
        let mut reader = Reader::new(&bytes[..]);
        while let Some(entry) = reader.next().unwrap() {
            let path = String::from_utf8(entry.path).unwrap();
            assert!(
                path != ".git/config" && path != ".git/index",
                "{path} was sent"
            );
            let mut sink = Vec::new();
            reader.data().read_to_end(&mut sink).unwrap();
        }
    }

    #[test]
    fn a_gitfile_that_does_not_link_back_is_not_followed() {
        let top = temp("no-link");
        let (wt, common) = layout(&top, false);
        // Some other directory that names the same worktree.
        let other = top.join("other");
        write(
            &other.join(".git"),
            &format!("gitdir: {}\n", common.join("worktrees/wt").display()),
        );
        assert!(of(&other).is_none());
        // And one that names a directory that is not a worktree's at all.
        let stray = top.join("stray");
        write(&stray.join(".git"), &format!("gitdir: {}\n", top.display()));
        assert!(of(&stray).is_none());
        assert_eq!(exclude_file(&stray), stray.join(".git/info/exclude"));
        // An ordinary checkout is not a worktree.
        assert!(of(common.parent().unwrap()).is_none());
        assert!(of(&wt).is_some());
    }
}
