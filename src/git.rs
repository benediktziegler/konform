use crate::diff_scope::{parse_unified_diff, ChangedLines};
use crate::types::ChangedFiles;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

fn git_lines(args: &[&str]) -> Vec<String> {
    Command::new("git")
        .args(args)
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Return the set of files considered "changed" for violation routing.
/// Mirrors the Python `get_changed_files` function exactly.
pub fn get_changed_files() -> ChangedFiles {
    let mut staged = git_lines(&["diff", "--cached", "--name-only"]);
    let not_staged = git_lines(&["diff", "--name-only"]);
    staged.extend(not_staged);

    if !staged.is_empty() {
        return ChangedFiles {
            files: staged.into_iter().collect::<HashSet<_>>(),
        };
    }

    let committed = git_lines(&["diff", "--name-only", "HEAD~1", "HEAD"]);
    ChangedFiles {
        files: committed.into_iter().collect::<HashSet<_>>(),
    }
}

/// Run git and return stdout, or a message naming the failed command.
fn git_output(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The top-level directory of the git work tree containing `cwd`.
pub fn toplevel(cwd: &Path) -> Result<PathBuf, String> {
    let out = git_output(cwd, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(String::from_utf8_lossy(&out).trim_end()))
}

/// Lines changed in the working tree relative to the merge base of `rev` and
/// `HEAD`: committed, staged and unstaged edits, plus untracked files (wholly
/// changed). Any git failure is an error, never an empty set.
pub fn changed_lines_since(rev: &str, cwd: &Path) -> Result<ChangedLines, String> {
    let root = toplevel(cwd)?;
    let base = git_output(&root, &["merge-base", "--end-of-options", rev, "HEAD"])?;
    let base = String::from_utf8_lossy(&base).trim().to_owned();
    let diff = git_output(
        &root,
        &[
            "diff",
            "--unified=0",
            "--no-color",
            "--no-ext-diff",
            "-M",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &base,
            "--",
        ],
    )?;
    let mut parsed = parse_unified_diff(&String::from_utf8_lossy(&diff));
    let untracked = git_output(
        &root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--full-name",
            "-z",
        ],
    )?;
    for name in String::from_utf8_lossy(&untracked)
        .split('\0')
        .filter(|n| !n.is_empty())
    {
        parsed.insert(name.to_owned(), vec![(1, usize::MAX)]);
    }
    Ok(ChangedLines::from_parsed(&root, parsed))
}

/// Parse a unified diff, resolving its paths against the git top-level
/// directory (or `cwd` outside a repository).
pub fn changed_lines_from_diff(text: &str, cwd: &Path) -> ChangedLines {
    let root = toplevel(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    ChangedLines::from_parsed(&root, parse_unified_diff(text))
}

/// Resolve `.` and `..` components of an absolute path.
///
/// `std::path::absolute` keeps `..`, so `/proj/../other` would otherwise have
/// `/proj` among its ancestors. A `..` that follows a symlink is resolved
/// against the link target (as the OS would), everything else is purely
/// lexical, so paths without `..` are returned unchanged (no `/var` ->
/// `/private/var` rewriting, no `\\?\` verbatim prefixes).
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if out.is_symlink() {
                    if let Ok(real) = out.canonicalize() {
                        out = strip_verbatim(real);
                    }
                }
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `s` without a leading Windows `\\?\` verbatim prefix, unless it is a UNC path.
fn verbatim_stripped(s: &str) -> Option<&str> {
    s.strip_prefix(r"\\?\")
        .filter(|rest| !rest.starts_with("UNC\\"))
}

/// Drop the Windows `\\?\` verbatim prefix that `canonicalize` adds.
pub(crate) fn strip_verbatim(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(verbatim_stripped) {
        Some(rest) if cfg!(windows) => PathBuf::from(rest),
        _ => path,
    }
}

/// Walk upward from `anchor` looking for `.git` or `pyproject.toml`.
///
/// The anchor is made absolute first so relative anchors such as `.` or
/// `a.py` still walk up past the current directory.
pub fn find_repo_root(anchor: &Path) -> Option<PathBuf> {
    find_repo_root_in(anchor, &std::env::current_dir().ok()?)
}

/// [`find_repo_root`] with relative anchors resolved against `base`.
fn find_repo_root_in(anchor: &Path, base: &Path) -> Option<PathBuf> {
    let anchor = normalize(&base.join(anchor));
    let start = if anchor.is_file() {
        anchor.parent()?.to_path_buf()
    } else {
        anchor
    };
    for dir in start.ancestors() {
        if dir.join(".git").exists() || dir.join("pyproject.toml").exists() {
            return Some(dir.to_path_buf());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_root_from_nested_dir_and_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
        let nested = tmp.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("x.py"), "").unwrap();
        assert_eq!(find_repo_root(&nested), Some(tmp.path().to_path_buf()));
        assert_eq!(
            find_repo_root(&nested.join("x.py")),
            Some(tmp.path().to_path_buf())
        );
    }

    #[test]
    fn verbatim_prefix_is_stripped_except_for_unc() {
        assert_eq!(verbatim_stripped(r"\\?\C:\proj"), Some(r"C:\proj"));
        assert_eq!(verbatim_stripped(r"\\?\UNC\host\share"), None);
        assert_eq!(verbatim_stripped(r"C:\proj"), None);
        // Only Windows rewrites the path; elsewhere it is returned untouched.
        let p = PathBuf::from(r"\\?\C:\proj");
        let expected = if cfg!(windows) {
            PathBuf::from(r"C:\proj")
        } else {
            p.clone()
        };
        assert_eq!(strip_verbatim(p), expected);
    }

    #[test]
    fn finds_git_dir_root() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        assert_eq!(find_repo_root(tmp.path()), Some(tmp.path().to_path_buf()));
    }

    #[test]
    fn relative_anchor_is_made_absolute() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/a.py"), "").unwrap();
        let root = Some(tmp.path().to_path_buf());
        assert_eq!(find_repo_root_in(Path::new("src"), tmp.path()), root);
        assert_eq!(find_repo_root_in(Path::new("."), tmp.path()), root);
        assert_eq!(find_repo_root_in(Path::new("src/a.py"), tmp.path()), root);
        // The public entry point resolves against the process cwd.
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(find_repo_root(Path::new(".")), find_repo_root(&cwd));
    }

    #[test]
    fn dotdot_components_are_resolved_before_walking_up() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(proj.join("sub")).unwrap();
        std::fs::create_dir_all(other.join("deep")).unwrap();
        std::fs::write(proj.join("pyproject.toml"), "").unwrap();
        // `other` has no marker of its own; `proj/../other` must not pick up
        // `proj` as an ancestor.
        assert_eq!(find_repo_root(&proj.join("../other")), None);
        assert_eq!(find_repo_root(&proj.join("../other/deep")), None);
        // `.` and `..` inside the project still resolve to the project root.
        assert_eq!(find_repo_root(&proj.join("sub/./..")), Some(proj.clone()));
        assert_eq!(
            find_repo_root(&other.join("../proj/sub/../sub")),
            Some(proj)
        );
        // Non-existent trailing components are resolved lexically.
        assert_eq!(
            normalize(&tmp.path().join("a/b/../c")),
            tmp.path().join("a/c")
        );
    }

    #[cfg(unix)]
    #[test]
    fn dotdot_after_symlink_follows_the_link_target() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real/inner");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(tmp.path().join("real/pyproject.toml"), "").unwrap();
        std::fs::create_dir(tmp.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("elsewhere/link")).unwrap();
        // `elsewhere/link/..` is `real`, not `elsewhere`.
        let root = find_repo_root(&tmp.path().join("elsewhere/link/..")).unwrap();
        assert_eq!(
            root.canonicalize().unwrap(),
            tmp.path().join("real").canonicalize().unwrap()
        );
    }
}
