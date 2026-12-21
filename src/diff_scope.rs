//! Restrict a check to the lines a change touched (`--changed-since`,
//! `--diff-file`).
//!
//! A hand-written unified-diff parser records, per file, the new-side line
//! ranges that were added or modified. A violation is in scope when its
//! `[line, end_line]` overlaps one of them.

use crate::git::{normalize, strip_verbatim};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Sorted, merged, 1-based inclusive line ranges.
type Ranges = Vec<(usize, usize)>;

/// Changed line ranges per absolute, normalized file path.
#[derive(Debug, Default, Clone)]
pub struct ChangedLines {
    files: HashMap<PathBuf, Ranges>,
}

impl ChangedLines {
    /// Build from parsed paths, resolving relative ones against `root`.
    pub fn from_parsed(root: &Path, parsed: HashMap<String, Ranges>) -> Self {
        // Same resolution as the lookup in `ranges`, so both sides agree: git
        // reports the real long path (`C:/Users/runneradmin`, `/private/var`),
        // while a walk may see a short or symlinked one (`RUNNER~1`, `/var`).
        let root = resolve(root);
        let mut files: HashMap<PathBuf, Ranges> = HashMap::new();
        for (path, ranges) in parsed {
            files
                .entry(resolve(&root.join(path)))
                .or_default()
                .extend(ranges);
        }
        for ranges in files.values_mut() {
            merge_ranges(ranges);
        }
        ChangedLines { files }
    }

    /// Changed files that do not exist on disk, sorted. A non-empty result
    /// for a hand-supplied diff usually means its paths do not match the tree.
    pub fn missing_files(&self) -> Vec<&Path> {
        let mut v: Vec<&Path> = self
            .files
            .iter()
            .filter(|(p, r)| !r.is_empty() && !p.exists())
            .map(|(p, _)| p.as_path())
            .collect();
        v.sort();
        v
    }

    /// Whether the diff touches `path` at all (even a pure deletion or rename
    /// entry is kept out: only files with added lines count).
    pub fn contains_file(&self, path: &Path) -> bool {
        self.ranges(path).is_some_and(|r| !r.is_empty())
    }

    /// Whether `[line, end_line]` overlaps a changed line of `path`.
    pub fn overlaps(&self, path: &Path, line: usize, end_line: usize) -> bool {
        let Some(ranges) = self.ranges(path) else {
            return false;
        };
        let end_line = end_line.max(line);
        let i = ranges.partition_point(|&(_, end)| end < line);
        ranges.get(i).is_some_and(|&(start, _)| start <= end_line)
    }

    /// Move the changed lines of `path` from `old` to `new` content, after a
    /// fix rewrote the file. Lines the fix removed drop out; a replaced
    /// block maps to the whole block that replaced it.
    pub fn remap(&mut self, path: &Path, old: &str, new: &str) {
        use similar::{DiffOp, TextDiff};
        let Some(ranges) = self.files.get_mut(&resolve(path)) else {
            return;
        };
        let diff = TextDiff::from_lines(old, new);
        // Index = 1-based old line; value = the new lines it became.
        let mut map: Vec<Option<(usize, usize)>> = vec![None; old.lines().count() + 1];
        for op in diff.ops() {
            match *op {
                DiffOp::Equal {
                    old_index,
                    new_index,
                    len,
                } => {
                    for i in 0..len {
                        map[old_index + i + 1] = Some((new_index + i + 1, new_index + i + 1));
                    }
                }
                DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    for i in 0..old_len {
                        map[old_index + i + 1] = Some((new_index + 1, new_index + new_len));
                    }
                }
                DiffOp::Delete { .. } | DiffOp::Insert { .. } => {}
            }
        }
        let mut out: Ranges = Vec::new();
        for &(start, end) in ranges.iter() {
            let end = end.min(map.len().saturating_sub(1));
            for line in start..=end {
                if let Some(Some(r)) = map.get(line) {
                    out.push(*r);
                }
            }
        }
        merge_ranges(&mut out);
        *ranges = out;
    }

    fn ranges(&self, path: &Path) -> Option<&Ranges> {
        self.files.get(&resolve(path))
    }
}

/// The absolute, normalized form of `path` with its directory canonicalized
/// when that exists. Only the directory: a symlinked file stays its own path,
/// so a change to `real.py` does not put `alias.py -> real.py` in scope.
fn resolve(path: &Path) -> PathBuf {
    let abs = normalize(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    match (abs.parent(), abs.file_name()) {
        (Some(dir), Some(name)) => match dir.canonicalize() {
            Ok(real) => strip_verbatim(real).join(name),
            Err(_) => abs,
        },
        _ => abs,
    }
}

fn merge_ranges(ranges: &mut Ranges) {
    ranges.sort_unstable();
    let mut out: Ranges = Vec::with_capacity(ranges.len());
    for &(s, e) in ranges.iter() {
        match out.last_mut() {
            Some(last) if s <= last.1.saturating_add(1) => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    *ranges = out;
}

/// Parse a unified diff into added/modified new-side line ranges per new path.
///
/// Hunk bodies are always counted line by line, so patches made with
/// `--unified=0` and with context both work. Deleted files, binary files and
/// pure renames contribute no lines.
pub fn parse_unified_diff(text: &str) -> HashMap<String, Ranges> {
    // `git diff --color=always` output: drop the SGR escapes first.
    let text = &*strip_ansi(text);
    let mut out: HashMap<String, Ranges> = HashMap::new();
    let mut current: Option<String> = None;
    // The `diff --git` header and `---` path of the current file, used to
    // tell git's path prefixes (`a/`/`b/`, `i/`/`w/`, none) from real paths.
    let mut git_header: Option<&str> = None;
    let mut old_path: Option<String> = None;
    let (mut old_rem, mut new_rem, mut new_line) = (0usize, 0usize, 0usize);

    for line in text.lines() {
        if old_rem > 0 || new_rem > 0 {
            match line.as_bytes().first() {
                Some(b'+') => {
                    if let Some(path) = &current {
                        push_line(out.entry(path.clone()).or_default(), new_line);
                    }
                    new_line += 1;
                    new_rem = new_rem.saturating_sub(1);
                    continue;
                }
                Some(b'-') => {
                    old_rem = old_rem.saturating_sub(1);
                    continue;
                }
                Some(b' ') | None => {
                    new_line += 1;
                    old_rem = old_rem.saturating_sub(1);
                    new_rem = new_rem.saturating_sub(1);
                    continue;
                }
                Some(b'\\') => continue,
                // Malformed hunk: stop counting and treat as a header.
                _ => {
                    old_rem = 0;
                    new_rem = 0;
                }
            }
        }
        if line.starts_with("diff ") {
            current = None;
            old_path = None;
            git_header = line.strip_prefix("diff --git ");
        } else if let Some(rest) = line.strip_prefix("--- ") {
            old_path = header_path(rest);
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            current = header_path(rest).map(|new| {
                let old = old_path
                    .clone()
                    .or_else(|| old_from_git_header(git_header?, rest));
                strip_diff_prefix(new, old.as_deref())
            });
            if let Some(path) = &current {
                out.entry(path.clone()).or_default();
            }
        } else if let Some(rest) = line.strip_prefix("@@ ") {
            if let Some((_, old_n, start, new_n)) = parse_hunk_header(rest) {
                old_rem = old_n;
                new_rem = new_n;
                new_line = start;
            }
        }
    }
    out.retain(|_, ranges| !ranges.is_empty());
    out
}

/// Remove ANSI SGR sequences (`ESC [ ... m`).
fn strip_ansi(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\x1b') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

fn push_line(ranges: &mut Ranges, line: usize) {
    match ranges.last_mut() {
        Some(last) if last.1 + 1 == line => last.1 = line,
        _ => ranges.push((line, line)),
    }
}

/// `-a[,b] +c[,d] @@ ...` -> (a, b, c, d); a missing count is 1.
fn parse_hunk_header(rest: &str) -> Option<(usize, usize, usize, usize)> {
    let mut parts = rest.split_whitespace();
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let pair = |s: &str| -> Option<(usize, usize)> {
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    };
    let (a, b) = pair(old)?;
    let (c, d) = pair(new)?;
    Some((a, b, c, d))
}

/// The path of a `---` / `+++` header as written (prefix included), or
/// `None` for `/dev/null`.
fn header_path(rest: &str) -> Option<String> {
    let rest = rest.trim_end_matches(['\r', '\n']);
    let path = if rest.starts_with('"') {
        unquote(rest)?
    } else {
        // `diff -u` appends "\t<timestamp>"; git appends a bare tab for
        // paths with spaces.
        rest.split('\t').next().unwrap_or(rest).to_owned()
    };
    (path != "/dev/null").then_some(path)
}

/// For a new file (`--- /dev/null`), the old side of `diff --git <old> <new>`,
/// which git writes with the source prefix even then.
fn old_from_git_header(header: &str, new_rest: &str) -> Option<String> {
    let new_raw = new_rest.trim_end_matches(['\r', '\n']).split('\t').next()?;
    let old_raw = header.strip_suffix(new_raw)?.strip_suffix(' ')?;
    if old_raw.starts_with('"') {
        unquote(old_raw)
    } else {
        Some(old_raw.to_owned())
    }
}

/// Remove git's destination prefix from `new`. Git prefixes both sides with a
/// one-letter directory that differs between them (`a/`/`b/` by default,
/// `i/`/`w/` etc. with `diff.mnemonicPrefix`) and with nothing under
/// `diff.noprefix`, so the prefix is stripped only when the old side has a
/// different one-letter first directory. Without an old side, fall back to
/// stripping `b/`.
fn strip_diff_prefix(new: String, old: Option<&str>) -> String {
    fn one_letter_dir(p: &str) -> Option<(char, &str)> {
        let (dir, rest) = p.split_once('/')?;
        let mut chars = dir.chars();
        let c = chars.next()?;
        (chars.next().is_none() && !rest.is_empty()).then_some((c, rest))
    }
    let stripped = match (one_letter_dir(&new), old) {
        (Some((n, rest)), Some(old)) => match one_letter_dir(old) {
            Some((o, _)) if o != n => Some(rest),
            _ => None,
        },
        (Some(('b', rest)), None) => Some(rest),
        _ => None,
    };
    stripped.map(str::to_owned).unwrap_or(new)
}

/// Undo git's C-style quoting (`"a\tb\303\251"`), including a trailing tab
/// and timestamp after the closing quote.
fn unquote(s: &str) -> Option<String> {
    let inner = s.strip_prefix('"')?;
    let bytes = inner.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return String::from_utf8(out).ok(),
            b'\\' => {
                i += 1;
                let c = *bytes.get(i)?;
                match c {
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    b'a' => out.push(7),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'v' => out.push(11),
                    b'0'..=b'7' => {
                        let mut v = 0u32;
                        let mut n = 0;
                        while n < 3 && i < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
                            v = v * 8 + u32::from(bytes[i] - b'0');
                            i += 1;
                            n += 1;
                        }
                        out.push(v as u8);
                        continue;
                    }
                    other => out.push(other),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Vec<(String, Ranges)> {
        let mut v: Vec<_> = parse_unified_diff(text).into_iter().collect();
        v.sort();
        v
    }

    #[test]
    fn mnemonic_and_missing_prefixes() {
        let mnemonic = "diff --git i/src/x.py w/src/x.py\n--- i/src/x.py\n+++ w/src/x.py\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(parse(mnemonic), vec![("src/x.py".into(), vec![(1, 1)])]);
        // diff.noprefix with a real top-level directory named `b`.
        let noprefix = "diff --git b/x.py b/x.py\n--- b/x.py\n+++ b/x.py\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(parse(noprefix), vec![("b/x.py".into(), vec![(1, 1)])]);
        // New files: the prefix comes from the `diff --git` header.
        let new_mnemonic = "diff --git c/n.py w/n.py\nnew file mode 100644\n--- /dev/null\n+++ w/n.py\n@@ -0,0 +1 @@\n+x\n";
        assert_eq!(parse(new_mnemonic), vec![("n.py".into(), vec![(1, 1)])]);
        let new_noprefix = "diff --git b/n.py b/n.py\nnew file mode 100644\n--- /dev/null\n+++ b/n.py\n@@ -0,0 +1 @@\n+x\n";
        assert_eq!(parse(new_noprefix), vec![("b/n.py".into(), vec![(1, 1)])]);
    }

    #[test]
    fn zero_context_hunks() {
        let d = "diff --git a/x.py b/x.py\n--- a/x.py\n+++ b/x.py\n\
@@ -3 +3,2 @@\n-old\n+new1\n+new2\n@@ -10,0 +12 @@\n+added\n";
        assert_eq!(parse(d), vec![("x.py".into(), vec![(3, 4), (12, 12)])]);
    }

    #[test]
    fn context_hunks() {
        let d = "--- a/x.py\n+++ b/x.py\n@@ -1,5 +1,6 @@\n a\n b\n+new\n c\n-gone\n d\n e\n";
        assert_eq!(parse(d), vec![("x.py".into(), vec![(3, 3)])]);
    }

    #[test]
    fn deletion_only_has_no_lines() {
        let d = "--- a/x.py\n+++ b/x.py\n@@ -4,2 +3,0 @@\n-a\n-b\n";
        assert!(parse(d).is_empty());
    }

    #[test]
    fn new_file_and_deleted_file() {
        let d = "diff --git a/n.py b/n.py\nnew file mode 100644\n--- /dev/null\n+++ b/n.py\n\
@@ -0,0 +1,3 @@\n+a\n+b\n+c\ndiff --git a/d.py b/d.py\ndeleted file mode 100644\n\
--- a/d.py\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-x\n-y\n";
        assert_eq!(parse(d), vec![("n.py".into(), vec![(1, 3)])]);
    }

    #[test]
    fn rename_with_and_without_edits() {
        let d =
            "diff --git a/o.py b/p.py\nsimilarity index 100%\nrename from o.py\nrename to p.py\n\
diff --git a/q.py b/r.py\nsimilarity index 90%\nrename from q.py\nrename to r.py\n\
--- a/q.py\n+++ b/r.py\n@@ -2 +2 @@\n-a\n+b\n";
        assert_eq!(parse(d), vec![("r.py".into(), vec![(2, 2)])]);
    }

    #[test]
    fn quoted_and_spaced_paths() {
        let d = "--- \"a/s p\\303\\251.py\"\n+++ \"b/s p\\303\\251.py\"\n@@ -1 +1 @@\n-a\n+b\n\
--- a/w x.py\t\n+++ b/w x.py\t\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(
            parse(d),
            vec![
                ("s pé.py".into(), vec![(1, 1)]),
                ("w x.py".into(), vec![(1, 1)])
            ]
        );
    }

    #[test]
    fn multiple_files_and_no_newline_marker() {
        let d = "--- a/a.py\n+++ b/a.py\n@@ -1 +1 @@\n-x\n\\ No newline at end of file\n+y\n\
\\ No newline at end of file\n--- a/b.py\n+++ b/b.py\n@@ -5 +5 @@\n-x\n+y\n";
        assert_eq!(
            parse(d),
            vec![("a.py".into(), vec![(1, 1)]), ("b.py".into(), vec![(5, 5)])]
        );
    }

    #[test]
    fn binary_files_are_ignored() {
        let d = "diff --git a/i.png b/i.png\nBinary files a/i.png and b/i.png differ\n";
        assert!(parse(d).is_empty());
    }

    #[test]
    fn dash_content_inside_hunk_is_not_a_header() {
        let d = "--- a/x.py\n+++ b/x.py\n@@ -1,2 +1,2 @@\n--- a/y\n+++ b/y\n";
        assert_eq!(parse(d), vec![("x.py".into(), vec![(1, 1)])]);
    }

    #[test]
    fn ranges_merge_and_overlap_edges() {
        let mut parsed = HashMap::new();
        parsed.insert("f.py".to_owned(), vec![(5, 6), (7, 7), (20, 22), (1, 2)]);
        let cl = ChangedLines::from_parsed(Path::new("/proj"), parsed);
        let f = Path::new("/proj/f.py");
        assert_eq!(cl.ranges(f).unwrap(), &vec![(1, 2), (5, 7), (20, 22)]);
        assert!(cl.contains_file(f));
        assert!(!cl.contains_file(Path::new("/proj/g.py")));
        assert!(cl.overlaps(f, 2, 2));
        assert!(!cl.overlaps(f, 3, 4));
        assert!(cl.overlaps(f, 3, 5)); // multi-line violation reaches line 5
        assert!(cl.overlaps(f, 18, 20)); // ... or ends on a changed line
        assert!(!cl.overlaps(f, 8, 19));
        assert!(!cl.overlaps(Path::new("/proj/g.py"), 1, 1));
    }

    #[cfg(unix)]
    #[test]
    fn a_root_reached_through_a_symlink_still_matches() {
        // git reports the real path; a walk may go through a link (macOS
        // `/var` -> `/private/var`, Windows 8.3 names behave the same way).
        let real = tempfile::tempdir().unwrap();
        std::fs::write(real.path().join("f.py"), "x = 1\n").unwrap();
        let links = tempfile::tempdir().unwrap();
        let link = links.path().join("link");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        let mut parsed = HashMap::new();
        parsed.insert("f.py".to_owned(), vec![(1, 1)]);
        let cl = ChangedLines::from_parsed(real.path(), parsed);
        assert!(cl.contains_file(&link.join("f.py")));
        assert!(cl.overlaps(&link.join("f.py"), 1, 1));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_is_not_its_target() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.py"), "x = 1\n").unwrap();
        std::os::unix::fs::symlink("real.py", dir.path().join("alias.py")).unwrap();
        let mut parsed = HashMap::new();
        parsed.insert("real.py".to_owned(), vec![(1, 1)]);
        let cl = ChangedLines::from_parsed(dir.path(), parsed);
        assert!(cl.contains_file(&dir.path().join("real.py")));
        assert!(!cl.contains_file(&dir.path().join("alias.py")));
    }

    #[test]
    fn colored_diffs_are_parsed() {
        let d = "\x1b[1mdiff --git a/x.py b/x.py\x1b[m\n\x1b[1m--- a/x.py\x1b[m\n\
                 \x1b[1m+++ b/x.py\x1b[m\n\x1b[36m@@ -1,0 +2 @@\x1b[m\n\x1b[32m+y\x1b[m\n";
        assert_eq!(parse(d), vec![("x.py".into(), vec![(2, 2)])]);
    }

    #[test]
    fn remap_follows_lines_a_fix_moved() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f.py");
        std::fs::write(&f, "").unwrap();
        let mut parsed = HashMap::new();
        parsed.insert("f.py".to_owned(), vec![(6, 6)]);
        let mut cl = ChangedLines::from_parsed(dir.path(), parsed);
        // The fix merges lines 1-2 into one: old line 6 is new line 5.
        let old = "import a\nimport b\n\n\nx = 1\nbreakpoint()\n";
        let new = "import a, b\n\n\nx = 1\nbreakpoint()\n";
        cl.remap(&f, old, new);
        assert!(cl.overlaps(&f, 5, 5));
        assert!(!cl.overlaps(&f, 6, 6));
    }
}
