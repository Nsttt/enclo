//! Which paths `enclo push` leaves out: the `.gitignore` rules of the tree,
//! read the way git reads them, and the patterns of `--exclude`.
//!
//! Read: a `.gitignore` in every directory, for its subtree, and
//! `.git/info/exclude` at the root, or a worktree's repository's. Not read: the global excludes file and
//! git's index, so a file that is ignored and also committed is left out.
//!
//! The syntax is git's: comments, blank lines, `!` to negate, a trailing `/`
//! for directories only, a leading or inner `/` to anchor a pattern to its
//! file's directory, `*`, `?`, `[...]`, `**/`, `/**`, `/**/`, and backslash
//! escapes. The last pattern that matches decides, and a deeper file's
//! patterns come after a shallower one's, then `--exclude` last of all. A
//! path under an ignored directory cannot be included again, since the walk
//! never enters that directory.
//!
//! `.git` itself is not ignored: a pushed checkout is a checkout. A
//! worktree's `.git` file is replaced with its repository: see
//! `worktree.rs`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The largest ignore file read. A larger one is left unread.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// One line of an ignore file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    negate: bool,
    dir_only: bool,
    /// Matched against the whole path below `base`, and not only against
    /// the last component.
    anchored: bool,
    segments: Vec<Segment>,
    /// The directory of the file it came from, relative to the root.
    base: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Segment {
    Glob(Vec<u8>),
    /// `**`: any number of components, none included.
    Any,
    /// `**` at the end: one component or more.
    AnyBelow,
}

/// Reads one line of an ignore file whose directory is `base`. `None` for a
/// blank line or a comment.
pub fn parse_line(line: &[u8], base: &Path) -> Option<Pattern> {
    let mut line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.is_empty() || line.starts_with(b"#") {
        return None;
    }
    // Trailing spaces go, unless the last one is escaped.
    while line.ends_with(b" ") && !line.ends_with(b"\\ ") {
        line = &line[..line.len() - 1];
    }
    if line.is_empty() {
        return None;
    }
    let mut negate = false;
    if let Some(rest) = line.strip_prefix(b"!") {
        negate = true;
        line = rest;
    } else if line.starts_with(b"\\!") || line.starts_with(b"\\#") {
        line = &line[1..];
    }
    let mut dir_only = false;
    if line.len() > 1 && line.ends_with(b"/") && !line.ends_with(b"\\/") {
        dir_only = true;
        line = &line[..line.len() - 1];
    }
    let anchored = line.contains(&b'/');
    let line = line.strip_prefix(b"/").unwrap_or(line);
    if line.is_empty() {
        return None;
    }
    let parts: Vec<&[u8]> = line.split(|&b| b == b'/').collect();
    let last = parts.len() - 1;
    let segments = parts
        .iter()
        .enumerate()
        .filter(|(_, part)| !part.is_empty())
        .map(|(n, part)| match *part {
            b"**" if n == last && n > 0 => Segment::AnyBelow,
            b"**" => Segment::Any,
            glob => Segment::Glob(glob.to_vec()),
        })
        .collect();
    Some(Pattern {
        negate,
        dir_only,
        anchored,
        segments,
        base: base.to_owned(),
    })
}

impl Pattern {
    /// Whether this pattern matches `path`, relative to the root. `None`
    /// when the path is not below the pattern's directory.
    fn matches(&self, path: &Path, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let Ok(below) = path.strip_prefix(&self.base) else {
            return false;
        };
        let parts: Vec<&[u8]> = below
            .components()
            .map(|c| c.as_os_str().as_encoded_bytes())
            .collect();
        if parts.is_empty() {
            return false;
        }
        if self.anchored {
            match_segments(&self.segments, &parts)
        } else {
            match &self.segments[..] {
                [Segment::Glob(glob)] => glob_match(glob, parts[parts.len() - 1]),
                _ => false,
            }
        }
    }
}

fn match_segments(pattern: &[Segment], path: &[&[u8]]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((Segment::Any, rest)) => {
            match_segments(rest, path) || (!path.is_empty() && match_segments(pattern, &path[1..]))
        }
        Some((Segment::AnyBelow, _)) => !path.is_empty(),
        Some((Segment::Glob(glob), rest)) => {
            !path.is_empty() && glob_match(glob, path[0]) && match_segments(rest, &path[1..])
        }
    }
}

/// Matches one path component against a glob with `*`, `?`, `[...]` and
/// backslash escapes.
pub fn glob_match(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    // Where the last `*` was, and where in the name it would match next.
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() {
            match pattern[p] {
                b'*' => {
                    star = Some((p, n));
                    p += 1;
                    continue;
                }
                b'?' => {
                    p += 1;
                    n += 1;
                    continue;
                }
                b'[' => {
                    if let Some((matched, next)) = class(&pattern[p..], name[n])
                        && matched
                    {
                        p += next;
                        n += 1;
                        continue;
                    }
                    if class(&pattern[p..], name[n]).is_none() && name[n] == b'[' {
                        p += 1;
                        n += 1;
                        continue;
                    }
                }
                b'\\' if p + 1 < pattern.len() => {
                    if pattern[p + 1] == name[n] {
                        p += 2;
                        n += 1;
                        continue;
                    }
                }
                literal => {
                    if literal == name[n] {
                        p += 1;
                        n += 1;
                        continue;
                    }
                }
            }
        }
        // No match here: let the last `*` take one more byte.
        match star {
            Some((at, from)) => {
                p = at + 1;
                n = from + 1;
                star = Some((at, from + 1));
            }
            None => return false,
        }
    }
    pattern[p..].iter().all(|&b| b == b'*')
}

/// A bracket expression at the start of `pattern`: whether `byte` is in it,
/// and how long the expression is. `None` when there is no closing `]`,
/// which makes the `[` an ordinary character.
fn class(pattern: &[u8], byte: u8) -> Option<(bool, usize)> {
    let mut i = 1;
    let negate = matches!(pattern.get(i), Some(b'!') | Some(b'^'));
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    loop {
        let &c = pattern.get(i)?;
        if c == b']' && !first {
            return Some((matched != negate, i + 1));
        }
        first = false;
        let (low, after) = if c == b'\\' {
            (*pattern.get(i + 1)?, i + 2)
        } else {
            (c, i + 1)
        };
        if pattern.get(after) == Some(&b'-') && pattern.get(after + 1).is_some_and(|&b| b != b']') {
            let (high, end) = if pattern[after + 1] == b'\\' {
                (*pattern.get(after + 2)?, after + 3)
            } else {
                (pattern[after + 1], after + 2)
            };
            matched |= low <= byte && byte <= high;
            i = end;
        } else {
            matched |= low == byte;
            i = after;
        }
    }
}

/// The rules for one tree.
pub struct Rules {
    root: PathBuf,
    read_files: bool,
    /// From `.git/info/exclude`.
    excluded: Vec<Pattern>,
    /// From `--exclude`, last of all.
    extra: Vec<Pattern>,
    /// The patterns of each directory's `.gitignore`, by the directory's
    /// path relative to the root, read the first time they are needed.
    files: HashMap<PathBuf, Vec<Pattern>>,
}

impl Rules {
    /// The rules for the tree at `root`. `extra` are `--exclude` patterns,
    /// anchored at the root as a root `.gitignore`'s would be. With
    /// `no_ignore` no ignore file is read, and only `extra` applies.
    pub fn new(root: &Path, extra: &[String], no_ignore: bool) -> Rules {
        let base = Path::new("");
        let excluded = if no_ignore {
            Vec::new()
        } else {
            read_patterns(&crate::worktree::exclude_file(root), base)
        };
        Rules {
            root: root.to_owned(),
            read_files: !no_ignore,
            excluded,
            extra: extra
                .iter()
                .filter_map(|line| parse_line(line.as_bytes(), base))
                .collect(),
            files: HashMap::new(),
        }
    }

    /// Whether `path`, relative to the root, is left out. Its parents are
    /// taken to be included, since the walk does not ask about a path below
    /// a directory that is left out.
    pub fn is_ignored(&mut self, path: &Path, is_dir: bool) -> bool {
        let mut ignored = None;
        let decide = |patterns: &[Pattern]| {
            for pattern in patterns.iter().rev() {
                if pattern.matches(path, is_dir) {
                    return Some(!pattern.negate);
                }
            }
            None
        };
        // Last match wins, so the most important patterns are looked at
        // first and the first that matches decides.
        if let Some(verdict) = decide(&self.extra) {
            return verdict;
        }
        if self.read_files {
            let mut dirs: Vec<PathBuf> = path.ancestors().skip(1).map(Path::to_path_buf).collect();
            // From the deepest directory up to the root.
            for dir in dirs.drain(..) {
                let root = &self.root;
                let patterns = self
                    .files
                    .entry(dir.clone())
                    .or_insert_with(|| read_patterns(&root.join(&dir).join(".gitignore"), &dir));
                if let Some(verdict) = decide(patterns) {
                    ignored = Some(verdict);
                    break;
                }
            }
            if ignored.is_none() {
                ignored = decide(&self.excluded);
            }
        }
        ignored.unwrap_or(false)
    }
}

/// The patterns of one ignore file. A file that is missing, a symlink, too
/// large or unreadable has none.
fn read_patterns(path: &Path, base: &Path) -> Vec<Pattern> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Vec::new();
    }
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    bytes
        .split(|&b| b == b'\n')
        .filter_map(|line| parse_line(line, base))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `pattern`, from a root `.gitignore`, ignores `path`.
    fn ignores(pattern: &str, path: &str, is_dir: bool) -> bool {
        let pattern = parse_line(pattern.as_bytes(), Path::new("")).unwrap();
        pattern.matches(Path::new(path), is_dir) && !pattern.negate
    }

    #[test]
    fn patterns_match_as_git_matches_them() {
        for (pattern, path, is_dir, expected) in [
            ("*.log", "a.log", false, true),
            ("*.log", "deep/down/b.log", false, true),
            ("*.log", "a.logx", false, false),
            ("/build", "build", true, true),
            ("/build", "src/build", true, false),
            ("build/", "src/build", true, true),
            ("build/", "src/build", false, false),
            ("doc/frotz", "doc/frotz", true, true),
            ("doc/frotz", "a/doc/frotz", true, false),
            ("foo/bar", "foo/bar", false, true),
            ("**/foo", "foo", false, true),
            ("**/foo", "a/b/foo", false, true),
            ("**/foo/bar", "x/foo/bar", false, true),
            ("abc/**", "abc/x", false, true),
            ("abc/**", "abc/x/y", false, true),
            ("abc/**", "abc", true, false),
            ("a/**/b", "a/b", false, true),
            ("a/**/b", "a/x/b", false, true),
            ("a/**/b", "a/x/y/b", false, true),
            ("a/**/b", "a/x/c", false, false),
            ("?.c", "x.c", false, true),
            ("?.c", "xy.c", false, false),
            ("[abc].txt", "b.txt", false, true),
            ("[a-c].txt", "d.txt", false, false),
            ("[!a-c].txt", "d.txt", false, true),
            ("[^a].txt", "a.txt", false, false),
            ("\\#hash", "#hash", false, true),
            ("\\!bang", "!bang", false, true),
            ("star\\*", "star*", false, true),
            ("star\\*", "starx", false, false),
            ("trailing\\ ", "trailing ", false, true),
            ("spaces   ", "spaces", false, true),
            ("[unclosed", "[unclosed", false, true),
            ("*", "anything", true, true),
        ] {
            assert_eq!(
                ignores(pattern, path, is_dir),
                expected,
                "{pattern:?} against {path:?}"
            );
        }
        assert!(parse_line(b"# comment", Path::new("")).is_none());
        assert!(parse_line(b"   ", Path::new("")).is_none());
        assert!(parse_line(b"", Path::new("")).is_none());
    }

    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("enclo-ignore-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, content) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        root
    }

    #[test]
    fn deeper_files_override_shallower_ones_and_the_last_match_wins() {
        let root = tree(
            "layers",
            &[
                (".gitignore", "*.tmp\n!keep.tmp\nbuild/\n"),
                ("sub/.gitignore", "!*.tmp\nlocal\n"),
                (".git/info/exclude", "secret\n"),
            ],
        );
        let mut rules = Rules::new(&root, &["*.bak".to_owned()], false);
        let mut check = |path: &str, is_dir: bool| rules.is_ignored(Path::new(path), is_dir);
        assert!(check("a.tmp", false));
        assert!(!check("keep.tmp", false));
        assert!(check("build", true));
        assert!(!check("build", false));
        // The nested file includes again what the root one left out.
        assert!(!check("sub/a.tmp", false));
        assert!(check("sub/local", false));
        assert!(!check("local", false));
        assert!(check("secret", false));
        assert!(check("deep/secret", false));
        assert!(check("x.bak", false));
        assert!(!check(".git", true));
        assert!(!check("plain.txt", false));

        // --no-ignore reads no file and keeps --exclude.
        let mut rules = Rules::new(&root, &["*.bak".to_owned()], true);
        assert!(!rules.is_ignored(Path::new("a.tmp"), false));
        assert!(rules.is_ignored(Path::new("x.bak"), false));
        // An --exclude of .git leaves it out.
        let mut rules = Rules::new(&root, &[".git".to_owned()], false);
        assert!(rules.is_ignored(Path::new(".git"), true));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_negation_under_an_excluded_directory_changes_nothing_for_the_walk() {
        let root = tree("under", &[(".gitignore", "logs/\n!logs/keep.log\n")]);
        let mut rules = Rules::new(&root, &[], false);
        // The directory is ignored, so the walk never asks about its files.
        assert!(rules.is_ignored(Path::new("logs"), true));
        fs::remove_dir_all(&root).unwrap();
    }
}
