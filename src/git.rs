use crate::util::{mtime_of, run};
use std::path::{Path, PathBuf};
use std::time::Duration;

const T: Duration = Duration::from_secs(60);

/// The nearest directory at or above `dir` holding a `.git`.
fn repo_dir(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|a| a.join(".git").symlink_metadata().is_ok())
}

/// False when the system will not open the repository's own files. git retries such an open
/// until `T` kills it, a minute for every question asked about every worktree of that repo.
fn readable(dir: &Path) -> bool {
    let Some(top) = repo_dir(dir) else { return true };
    let dot = top.join(".git");
    let head = if dot.is_dir() {
        dot.join("HEAD")
    } else {
        match crate::platform::read_to_string(&dot) {
            Ok(s) => top.join(s.trim().strip_prefix("gitdir:").unwrap_or("").trim()).join("HEAD"),
            Err(e) => return !crate::platform::blocked(&e),
        }
    };
    !crate::platform::open(&head).is_err_and(|e| crate::platform::blocked(&e))
}

/// `None`: git could not answer. Never read that as an answer.
fn git(dir: &Path, args: &[&str]) -> Option<crate::util::Out> {
    if !readable(dir) {
        return None;
    }
    // --no-optional-locks: our own `git status` must not refresh the index —
    // that would bump its mtime and make every worktree we inspect look active.
    let mut a = vec!["git", "--no-optional-locks", "-C"];
    let d = dir.to_string_lossy();
    a.push(&d);
    a.extend_from_slice(args);
    run(&a, None, T)
}

fn line(dir: &Path, args: &[&str]) -> Option<String> {
    git(dir, args)
        .filter(|o| o.ok)
        .map(|o| o.stdout.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn toplevel(dir: &Path) -> Option<PathBuf> {
    match git(dir, &["rev-parse", "--show-toplevel"]) {
        Some(o) => Some(o.stdout.trim()).filter(|s| o.ok && !s.is_empty()).map(PathBuf::from),
        // No answer is not "outside any repo": that would skip the checks a repo gets.
        None => repo_dir(dir).map(Path::to_path_buf),
    }
}

/// Ignored by .gitignore AND containing no tracked file.
pub fn ignored_untracked(top: &Path, p: &Path) -> bool {
    let rel = p
        .strip_prefix(top)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned();
    let ignored = git(top, &["check-ignore", "-q", "--no-index", "--", &rel])
        .map(|o| o.ok)
        .unwrap_or(false);
    ignored
        && git(top, &["ls-files", "--", &rel])
            .map(|o| o.ok && o.stdout.trim().is_empty())
            .unwrap_or(false)
}

/// Ignored, untracked entries of a checkout, collapsed to the outermost ignored directory.
pub fn ignored_entries(top: &Path) -> Vec<PathBuf> {
    git(top, &["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"])
        .filter(|o| o.ok)
        .map(|o| {
            o.stdout
                .split('\0')
                .filter(|r| !r.is_empty())
                .map(|r| top.join(r.trim_end_matches('/')))
                .collect()
        })
        .unwrap_or_default()
}

pub fn tracked(top: &Path, p: &Path) -> bool {
    let rel = p
        .strip_prefix(top)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned();
    git(top, &["ls-files", "--error-unmatch", "--", &rel])
        .map(|o| o.ok)
        .unwrap_or(true)
}

/// Newest mtime among the repo's git metadata (index, HEAD, reflog): moves on
/// any status/add/commit/checkout, i.e. whenever someone works in the tree.
pub fn activity(dir: &Path) -> i64 {
    let Some(gd) = line(dir, &["rev-parse", "--absolute-git-dir"]) else {
        return i64::MAX;
    };
    let gd = PathBuf::from(gd);
    ["index", "HEAD", "logs/HEAD"]
        .iter()
        .map(|f| mtime_of(&gd.join(f)))
        .max()
        .unwrap_or(0)
}

/// The gitdir a `.git` FILE points to, if it is a linked worktree (not a submodule).
pub fn linked_worktree_gitdir(wt: &Path) -> Option<PathBuf> {
    let s = crate::platform::read_to_string(&wt.join(".git")).ok()?;
    let gd = s.trim().strip_prefix("gitdir:")?.trim();
    let gd = if Path::new(gd).is_absolute() {
        PathBuf::from(gd)
    } else {
        wt.join(gd)
    };
    gd.parent()?
        .file_name()
        .filter(|n| *n == "worktrees")
        .map(|_| gd.clone())
}

pub fn dirty_count(wt: &Path) -> Option<usize> {
    git(wt, &["status", "--porcelain", "--untracked-files=normal"])
        .filter(|o| o.ok)
        .map(|o| o.stdout.lines().count())
}

/// The branch new work lands on: origin/HEAD, else main/master (remote or local).
pub fn base_ref(wt: &Path) -> Option<String> {
    if let Some(r) = line(
        wt,
        &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"],
    ) {
        return Some(r);
    }
    ["origin/main", "origin/master", "main", "master"]
        .iter()
        .find(|r| {
            git(wt, &["rev-parse", "--verify", "-q", r])
                .map(|o| o.ok)
                .unwrap_or(false)
        })
        .map(|r| r.to_string())
}

/// The checked-out branch, None when detached.
pub fn branch(wt: &Path) -> Option<String> {
    line(wt, &["symbolic-ref", "-q", "--short", "HEAD"])
}

/// HEAD is a (strict, no patch-equivalence) ancestor of `base`.
pub fn is_ancestor(wt: &Path, base: &str) -> bool {
    git(wt, &["merge-base", "--is-ancestor", "HEAD", base])
        .map(|o| o.ok)
        .unwrap_or(false)
}

/// Commits on HEAD that `base` lacks.
pub fn commits_not_in(wt: &Path, base: &str) -> usize {
    line(wt, &["rev-list", "--count", "HEAD", "--not", base])
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// Every commit on HEAD is in `base` — directly or as a patch-equivalent (rebased) copy.
pub fn merged_into(wt: &Path, base: &str) -> bool {
    if git(wt, &["merge-base", "--is-ancestor", "HEAD", base])
        .map(|o| o.ok)
        .unwrap_or(false)
    {
        return true;
    }
    git(wt, &["cherry", base, "HEAD"])
        .filter(|o| o.ok)
        .map(|o| !o.stdout.lines().any(|l| l.starts_with('+')))
        .unwrap_or(false)
}

/// The first of `base` then the existing `extra` refs that HEAD has landed in: strict
/// ancestry when `strict`, else ancestry or patch-equivalence.
pub fn landed_ref(wt: &Path, base: &str, extra: &[String], strict: bool) -> Option<String> {
    std::iter::once(base)
        .chain(extra.iter().map(String::as_str))
        .filter(|r| {
            r == &base
                || git(wt, &["rev-parse", "--verify", "-q", r]).map(|o| o.ok).unwrap_or(false)
        })
        .find(|r| if strict { is_ancestor(wt, r) } else { merged_into(wt, r) })
        .map(str::to_string)
}

/// The main checkout owning a linked worktree, for `git worktree remove`.
pub fn main_checkout(wt: &Path) -> Option<PathBuf> {
    let common = PathBuf::from(line(
        wt,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    common.parent().map(Path::to_path_buf)
}

pub fn remove_worktree(main: &Path, wt: &Path) -> bool {
    let w = wt.to_string_lossy();
    let ok = git(main, &["worktree", "remove", "--force", &w])
        .map(|o| o.ok)
        .unwrap_or(false);
    let _ = git(main, &["worktree", "prune"]);
    ok
}

/// HEAD not on a branch — often a deliberate pin that something references by path.
pub fn detached(wt: &Path) -> bool {
    git(wt, &["symbolic-ref", "-q", "HEAD"])
        .map(|o| !o.ok)
        .unwrap_or(true)
}

/// `git worktree lock`ed: someone said "keep".
pub fn locked(gitdir: &Path) -> bool {
    gitdir.join("locked").exists()
}

/// Stashes are repo-global: a clean worktree can still have work parked in a
/// stash entry that names its branch.
pub fn stash_names_branch(wt: &Path) -> bool {
    let Some(b) = line(wt, &["symbolic-ref", "-q", "--short", "HEAD"]) else {
        return false;
    };
    git(wt, &["stash", "list"])
        .map(|o| {
            o.stdout
                .lines()
                .any(|l| l.contains(&format!("On {b}:")) || l.contains(&format!("WIP on {b}:")))
        })
        .unwrap_or(true)
}

/// Directory names whose contents are regenerable by definition.
const ARTIFACT_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "build",
    "dist",
    ".dart_tool",
    ".gradle",
    ".cxx",
    "__pycache__",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".angular",
    ".turbo",
    ".parcel-cache",
    "coverage",
    ".venv",
    "venv",
    ".tox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "Pods",
    ".build",
];

/// Removing a worktree also deletes its IGNORED files (.env, local data, run
/// logs). Allowed: build-artifact dirs, symlinks, and files byte-identical to
/// the main checkout's copy (bootstrap-copied config). An ignored directory is
/// judged by what is inside it: one holding only symlinks (a link script's
/// `fixtures/<deps>/` pointing at shared checkouts) loses nothing either
/// (2026-12-02: 161 merged worktrees, 107 GiB, were kept for an 8 KiB dir of links).
/// Returns the first ignored path that would be lost.
pub fn ignored_data(wt: &Path, main: &Path) -> Option<String> {
    let o = git(
        wt,
        &[
            "status",
            "--porcelain",
            "--ignored",
            "--untracked-files=normal",
        ],
    )?;
    let mut budget = IGNORED_DIR_ENTRIES;
    for l in o.stdout.lines() {
        let Some(rel) = l.strip_prefix("!! ") else {
            continue;
        };
        let rel = rel.trim_end_matches('/');
        if let Some(lost) = ignored_loss(wt, main, Path::new(rel), &mut budget) {
            return Some(lost);
        }
    }
    None
}

/// Entries an ignored directory may hold before it simply counts as data.
const IGNORED_DIR_ENTRIES: usize = 10_000;

/// The first path under ignored `rel` whose removal would lose data, None when all of it is
/// regenerable: an artifact dir, a symlink, a file identical to the main checkout's copy, or a
/// directory of only such entries.
fn ignored_loss(wt: &Path, main: &Path, rel: &Path, budget: &mut usize) -> Option<String> {
    if rel
        .components()
        .any(|c| ARTIFACT_DIRS.contains(&c.as_os_str().to_string_lossy().as_ref()))
    {
        return None;
    }
    let p = wt.join(rel);
    let Ok(md) = std::fs::symlink_metadata(&p) else {
        return None;
    };
    if md.file_type().is_symlink() {
        return None;
    }
    let shown = rel.to_string_lossy().into_owned();
    if md.is_file() {
        if let (Ok(a), Ok(b)) = (crate::platform::read(&p), crate::platform::read(&main.join(rel))) {
            if a == b {
                return None;
            }
        }
        return Some(shown);
    }
    if !md.is_dir() {
        return Some(shown);
    }
    let Ok(rd) = crate::platform::read_dir(&p) else {
        return Some(shown);
    };
    for e in rd.flatten() {
        if *budget == 0 {
            return Some(shown);
        }
        *budget -= 1;
        if let Some(lost) = ignored_loss(wt, main, &rel.join(e.file_name()), budget) {
            return Some(lost);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn sh(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    }

    /// A branch landed on origin/dev only (origin/main untouched) is "landed" iff dev is listed.
    #[test]
    fn landed_ref_honours_integration_refs() {
        let d = std::env::temp_dir().join(format!("dr-landed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        sh(&d, &["init", "-q", "-b", "main"]);
        sh(&d, &["commit", "-q", "--allow-empty", "-m", "base"]);
        sh(&d, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        sh(&d, &["checkout", "-q", "-b", "task"]);
        sh(&d, &["commit", "-q", "--allow-empty", "-m", "work"]);
        sh(&d, &["update-ref", "refs/remotes/origin/dev", "HEAD"]);
        let dev = vec!["origin/dev".to_string()];
        assert_eq!(landed_ref(&d, "origin/main", &[], true), None);
        assert_eq!(landed_ref(&d, "origin/main", &[], false), None);
        assert_eq!(landed_ref(&d, "origin/main", &dev, true).as_deref(), Some("origin/dev"));
        assert_eq!(landed_ref(&d, "origin/main", &["origin/nope".into()], false), None);
        sh(&d, &["commit", "-q", "--allow-empty", "-m", "unlanded"]);
        assert_eq!(landed_ref(&d, "origin/main", &dev, false), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An ignored dir of symlinks is not data; an ignored dir holding one real file is.
    #[test]
    fn ignored_dir_of_symlinks_is_not_data() {
        let d = std::env::temp_dir().join(format!("dr-ign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (main, wt) = (d.join("main"), d.join("wt"));
        std::fs::create_dir_all(&main).unwrap();
        sh(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join(".gitignore"), "fixtures/links/\n.env\n").unwrap();
        sh(&main, &["add", ".gitignore"]);
        sh(&main, &["commit", "-q", "-m", "base"]);
        sh(&main, &["worktree", "add", "-q", "-b", "task", wt.to_str().unwrap()]);
        let links = wt.join("fixtures/links");
        std::fs::create_dir_all(links.join("nested")).unwrap();
        std::os::unix::fs::symlink(&main, links.join("dep")).unwrap();
        std::os::unix::fs::symlink(&main, links.join("nested/dep2")).unwrap();
        assert_eq!(ignored_data(&wt, &main), None);
        std::fs::write(links.join("nested/notes.txt"), "mine").unwrap();
        assert_eq!(ignored_data(&wt, &main).as_deref(), Some("fixtures/links/nested/notes.txt"));
        std::fs::remove_file(links.join("nested/notes.txt")).unwrap();
        std::fs::write(wt.join(".env"), "SECRET=1").unwrap();
        assert_eq!(ignored_data(&wt, &main).as_deref(), Some(".env"));
        std::fs::write(main.join(".env"), "SECRET=1").unwrap();
        assert_eq!(ignored_data(&wt, &main), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
