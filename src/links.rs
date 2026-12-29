//! Checkouts mounted into other checkouts by a plain symlink (`app/packages/lib -> ../../deps/lib`):
//! how a repo consumes a pinned sibling without a submodule or an npm spec. Nothing opens the
//! linked checkout until its user builds, so its `node_modules` looks like idle build output of
//! an idle project. That deleted the dependencies of a pinned checkout 13 worktrees link to, and
//! every one of their local builds failed until it was reinstalled (2026-12-29).
//!
//! The scan's walk already meets these symlinks, so the edges cost no second walk. They are
//! saved in the plan, for stage 2's re-check.
use crate::mounts::{self, Mount};
use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

/// (checkout holding the link, checkout it leads into), canonical, each pair once.
pub fn edges(symlinks: &[PathBuf], mounts: &[Mount]) -> Vec<(PathBuf, PathBuf)> {
    let mut memo = HashMap::new();
    let mut out = BTreeSet::new();
    for l in symlinks {
        let (Some(dir), Ok(target)) = (l.parent(), std::fs::read_link(l)) else { continue };
        // Never resolve into another mount: a dead network filesystem would hang the scan.
        let target = lexical(&dir.join(target));
        let on = |p: &Path| mounts::containing(mounts, p).map(|m| m.path.clone());
        if on(&target) != on(l) {
            continue;
        }
        let (Ok(dir), Ok(real)) = (std::fs::canonicalize(dir), std::fs::canonicalize(l)) else { continue };
        if !real.is_dir() {
            continue;
        }
        if let (Some(from), Some(to)) = (checkout(&dir, &mut memo), checkout(&real, &mut memo)) {
            if from != to {
                out.insert((from, to));
            }
        }
    }
    out.into_iter().collect()
}

/// Every checkout that reaches `top` through links, directly or through another checkout.
pub fn users<'a>(edges: &'a [(PathBuf, PathBuf)], top: &Path) -> Vec<&'a Path> {
    let mut seen: Vec<&Path> = Vec::new();
    let mut todo = vec![top];
    while let Some(t) = todo.pop() {
        for (from, _) in edges.iter().filter(|(_, to)| to == t) {
            if from != top && !seen.contains(&from.as_path()) {
                seen.push(from);
                todo.push(from);
            }
        }
    }
    seen
}

/// The nearest directory at or above `dir` with a `.git` (directory, or a worktree's file).
fn checkout(dir: &Path, memo: &mut HashMap<PathBuf, Option<PathBuf>>) -> Option<PathBuf> {
    if let Some(r) = memo.get(dir) {
        return r.clone();
    }
    let r = if dir.join(".git").exists() { Some(dir.to_path_buf()) } else { dir.parent().and_then(|p| checkout(p, memo)) };
    memo.insert(dir.to_path_buf(), r.clone());
    r
}

/// `a/b/../c` → `a/c`, without touching the filesystem.
fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_linked_checkout_knows_its_direct_and_indirect_users() {
        let d = std::env::temp_dir().join(format!("dr-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for r in ["app", "dep", "base", "other"] {
            std::fs::create_dir_all(d.join(r).join(".git")).unwrap();
            std::fs::create_dir_all(d.join(r).join("packages")).unwrap();
        }
        let d = std::fs::canonicalize(&d).unwrap();
        let ln = |to: &str, at: &str| {
            std::os::unix::fs::symlink(to, d.join(at)).unwrap();
            d.join(at)
        };
        let links = vec![
            ln("../../dep", "app/packages/dep"),
            ln("dep/packages", "app/packages/inner"), // reached through another link
            ln("../../base", "dep/packages/base"),
            ln("../packages", "other/packages/self"), // stays inside its own checkout
            ln("../../gone", "other/packages/gone"),  // dangling
        ];
        let e = edges(&links, &[]);
        let p = |r: &str| d.join(r);
        assert_eq!(e, vec![(p("app"), p("dep")), (p("dep"), p("base"))]);
        assert_eq!(users(&e, &p("dep")), vec![p("app").as_path()]);
        let mut u = users(&e, &p("base"));
        u.sort();
        assert_eq!(u, vec![p("app").as_path(), p("dep").as_path()]);
        assert!(users(&e, &p("app")).is_empty());
        let other_fs = |m: &str| Mount { path: PathBuf::from(m), fstype: "x".into(), opts: String::new() };
        let e = edges(&links[..1], &[other_fs("/"), other_fs(&p("dep").to_string_lossy())]);
        assert!(e.is_empty(), "a target on another mount is never resolved");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
