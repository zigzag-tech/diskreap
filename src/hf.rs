//! The Hugging Face hub cache (`~/.cache/huggingface/hub`), understood by its links rather
//! than by its directory entries.
//!
//! A repo (`models--org--name`, `datasets--…`, `spaces--…`) holds `snapshots/<rev>/<file>`
//! symlinks into content files. In HF's own layout those live in the repo's `blobs/`; a
//! deduplicating layout moves them to a store shared by every repo (`hub/blobs/<xx>/<sha>`,
//! with sidecars such as `<sha>.refs` / `<sha>.lock`) and leaves symlinks behind. Aging the
//! hub's top-level entries one by one (the generic `age-entries` rule) then sees each repo as
//! a few KiB of links and the shared store as ONE entry: nothing was ever reclaimable, and the
//! store itself would have gone as one unit the day it all looked idle (xc-tower-ubuntu,
//! 2026-12-02: 337 GiB hub, 0 B reclaimable).
//!
//! So the units here are:
//! - a **repo**: its own files plus every content file its symlinks resolve to inside the
//!   hub; last use is the newest use of any of them. Removing it also removes the content
//!   files no remaining repo links to.
//! - an **orphan**: a regular file in a `blobs` directory that no symlink anywhere in the hub
//!   resolves to (a deleted repo's leftovers in a shared store, a stale revision's blobs),
//!   with its sidecars (`<name>.<ext>` beside it). HF only ever opens content through a
//!   snapshot link, so nothing can load it; it goes after [`ORPHAN_IDLE_DAYS`] idle (a fresh
//!   download writes the blob before its link).
//!
//! Every unit is also kept while any of its files is open or mapped by a process, or a
//! service references the repo by path or names its model id (models.rs).

use crate::platform;
use crate::plan::Ctx;
use crate::util::{now, DAY};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// An unreferenced content file goes after this long unused (it may be mid-download).
pub const ORPHAN_IDLE_DAYS: i64 = 2;

const REPO_PREFIXES: &[&str] = &["models--", "datasets--", "spaces--"];

#[derive(Default)]
pub struct Pass {
    /// Allocated bytes of the whole hub.
    pub total: u64,
    /// Bytes reclaimable (measure) or reclaimed (delete).
    pub bytes: u64,
    /// Orphaned content files found (with their sidecars), reclaimable or not.
    pub orphans: usize,
    pub orphan_bytes: u64,
    /// Repos whose last use is beyond the horizon.
    pub idle_repos: Vec<String>,
    /// Repos kept only because a service names them, though their last use is beyond the horizon.
    pub named: usize,
}

struct Hub {
    root: PathBuf,
    /// repo dir -> its own regular files
    repo_files: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// (repo the link is in, None = outside any repo; the regular file inside the hub it resolves to)
    links: Vec<(Option<PathBuf>, PathBuf)>,
    /// every resolved link target in the hub
    linked: BTreeSet<PathBuf>,
    /// regular files in a `blobs` dir, outside any repo or inside one
    blob_files: Vec<PathBuf>,
}

fn is_repo(name: &str) -> bool {
    REPO_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Walk the hub without following links and without leaving its filesystem.
fn read_hub(root: &Path) -> Option<Hub> {
    let root = fs::canonicalize(root).ok()?;
    let dev = platform::dev(&fs::symlink_metadata(&root).ok()?);
    let mut h = Hub {
        root: root.clone(),
        repo_files: BTreeMap::new(),
        links: Vec::new(),
        linked: BTreeSet::new(),
        blob_files: Vec::new(),
    };
    // (dir, owning repo, inside a `blobs` dir)
    let mut stack: Vec<(PathBuf, Option<PathBuf>, bool)> = vec![(root.clone(), None, false)];
    while let Some((d, repo, in_blobs)) = stack.pop() {
        let Ok(rd) = crate::platform::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(m) = fs::symlink_metadata(&p) else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            if m.file_type().is_symlink() {
                let Ok(t) = fs::canonicalize(&p) else { continue };
                if t.starts_with(&h.root) && fs::metadata(&t).is_ok_and(|tm| tm.is_file()) {
                    h.linked.insert(t.clone());
                    h.links.push((repo.clone(), t));
                }
            } else if m.is_dir() {
                if platform::dev(&m) != dev {
                    continue;
                }
                let r = match &repo {
                    None if d == root && is_repo(&name) => {
                        h.repo_files.entry(p.clone()).or_default();
                        Some(p.clone())
                    }
                    r => r.clone(),
                };
                stack.push((p, r, in_blobs || name == "blobs"));
            } else if m.is_file() {
                if let Some(r) = &repo {
                    h.repo_files.entry(r.clone()).or_default().push(p.clone());
                }
                if in_blobs {
                    h.blob_files.push(p);
                }
            }
        }
    }
    Some(h)
}

fn stat(p: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(p).ok()
}

/// `<name>.<ext>` files beside `f` (a blob's `.refs`, `.lock`, …).
fn sidecars(f: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (f.parent(), f.file_name()) else {
        return vec![];
    };
    let prefix = format!("{}.", name.to_string_lossy());
    crate::platform::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .map(|e| e.path())
        .filter(|p| stat(p).is_some_and(|m| m.is_file()))
        .collect()
}

/// A file whose name is `<sibling>.<ext>` for an existing sibling file: judged with it.
fn is_sidecar(f: &Path) -> bool {
    let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match name.rfind('.') {
        Some(i) if i > 0 => stat(&f.with_file_name(&name[..i])).is_some_and(|m| m.is_file()),
        _ => false,
    }
}

/// (allocated bytes, newest last use) of a set of files.
fn usage<'a>(files: impl IntoIterator<Item = &'a PathBuf>) -> (u64, i64) {
    let (mut b, mut used) = (0, 0);
    for f in files {
        if let Some(m) = stat(f) {
            b += platform::alloc(&m);
            used = used.max(platform::last_use(&m));
        }
    }
    (b, used)
}

fn remove_all(files: &[PathBuf]) -> u64 {
    files
        .iter()
        .filter_map(|f| stat(f).map(|m| (f, platform::alloc(&m))))
        .filter(|(f, _)| fs::remove_file(f).is_ok())
        .map(|(_, b)| b)
        .sum()
}

/// Measure (delete=false) or prune (delete=true) a hub: repos unused for `days`, then
/// orphaned content files unused for [`ORPHAN_IDLE_DAYS`].
pub fn pass(dir: &Path, days: i64, cx: &Ctx, delete: bool) -> Pass {
    let mut r = Pass::default();
    let Some(h) = read_hub(dir) else { return r };
    r.total = crate::act::du(&h.root, cx.mounts);
    let t = now();
    let held = |f: &Path| cx.inuse.under(f).is_some();

    // Repos. A content file linked from a repo that stays is never removed with another.
    let mut going: BTreeSet<PathBuf> = BTreeSet::new();
    let targets_of = |repo: &Path| -> BTreeSet<PathBuf> {
        h.links
            .iter()
            .filter(|(r, t)| r.as_deref() == Some(repo) && !t.starts_with(repo))
            .map(|(_, t)| t.clone())
            .collect()
    };
    for (repo, own) in &h.repo_files {
        let targets = targets_of(repo);
        let (_, used_own) = usage(own);
        let (_, used_t) = usage(&targets);
        let dir_mtime = stat(repo).map(|m| platform::mtime(&m)).unwrap_or(t);
        let used = used_own.max(used_t).max(dir_mtime);
        if t - used < days * DAY
            || held(repo)
            || targets.iter().any(|f| held(f))
            || cx.refs.within(repo).is_some()
            || repo.join(".diskreap-keep").exists()
        {
            continue;
        }
        if cx.refs.names_model(&repo.file_name().unwrap_or_default().to_string_lossy()).is_some() {
            r.named += 1;
            continue;
        }
        r.idle_repos.push(repo.file_name().unwrap_or_default().to_string_lossy().into_owned());
        going.insert(repo.clone());
    }
    // Content any link outside the going repos resolves to (another repo's own blob too).
    let kept_links: BTreeSet<&PathBuf> = h
        .links
        .iter()
        .filter(|(r, _)| r.as_ref().is_none_or(|r| !going.contains(r)))
        .map(|(_, t)| t)
        .collect();
    for repo in &going {
        let exclusive: Vec<PathBuf> = targets_of(repo)
            .into_iter()
            .filter(|f| !kept_links.contains(f) && !going.iter().any(|g| f.starts_with(g)))
            .flat_map(|f| std::iter::once(f.clone()).chain(sidecars(&f)))
            .collect();
        let (own_b, _) = usage(&h.repo_files[repo]);
        let (ex_b, _) = usage(&exclusive);
        if !delete {
            r.bytes += own_b + ex_b;
        } else if crate::act::remove_tree(repo).is_ok() {
            r.bytes += own_b + remove_all(&exclusive);
        }
    }

    // Orphans: content no link resolves to, idle, not open; sidecars go with their file.
    for f in &h.blob_files {
        let dot = f.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
        if dot || h.linked.contains(f) || is_sidecar(f) {
            continue;
        }
        let side = sidecars(f);
        let unit: Vec<PathBuf> = std::iter::once(f.clone()).chain(side.iter().cloned()).collect();
        let (b, _) = usage(&unit);
        // Use = the content's own last use, or a write to a sidecar. Reading a sidecar (a
        // tool or a person listing `.refs` files) is not use of the content.
        let used = usage([f]).1.max(side.iter().filter_map(|s| stat(s)).map(|m| platform::mtime(&m)).max().unwrap_or(0));
        r.orphans += 1;
        r.orphan_bytes += b;
        let in_going_repo = going.iter().any(|g| f.starts_with(g));
        if in_going_repo
            || t - used < ORPHAN_IDLE_DAYS * DAY
            || unit.iter().any(|u| held(u))
            || f.ancestors().take_while(|a| a.starts_with(&h.root)).any(|a| a.join(".diskreap-keep").exists())
        {
            continue;
        }
        if !delete {
            r.bytes += b;
        } else {
            r.bytes += remove_all(&unit);
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Level, Policy};
    use crate::procs::{InUse, Refs};
    use std::os::unix::fs::symlink;

    fn old(p: &Path, days: i64) {
        let t = (now() - days * DAY) as libc::time_t;
        let ts = [
            libc::timespec { tv_sec: t, tv_nsec: 0 },
            libc::timespec { tv_sec: t, tv_nsec: 0 },
        ];
        let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    }

    fn file(p: &Path, kb: usize, days: i64) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![7u8; kb << 10]).unwrap();
        old(p, days);
    }

    /// The shared-blob layout: one repo's content lives in hub/blobs/xx/<sha> with sidecars.
    fn repo(hub: &Path, name: &str, sha: &str, days: i64) {
        let blob = hub.join("blobs").join(&sha[..2]).join(sha);
        file(&blob, 64, days);
        file(&blob.with_file_name(format!("{sha}.refs")), 1, days);
        let snap = hub.join(name).join("snapshots/rev1");
        fs::create_dir_all(&snap).unwrap();
        symlink(format!("../../../blobs/{}/{sha}", &sha[..2]), snap.join("model.safetensors")).unwrap();
        old(&snap.join("model.safetensors"), days);
        file(&hub.join(name).join("refs/main"), 1, days);
        for d in [snap.clone(), snap.parent().unwrap().to_path_buf(), hub.join(name).join("refs"), hub.join(name)] {
            old(&d, days);
        }
    }

    fn with_cx<R>(home: &Path, f: impl FnOnce(&Ctx) -> R) -> R {
        let inuse = InUse::from(&[]);
        let refs = Refs::default();
        let policy = Policy::for_level(Level::Low);
        let cx = Ctx { tmp_idle_days: 7, ram_tmp_idle_hours: 24, home, inuse: &inuse, refs: &refs, policy: &policy, mounts: &[] };
        f(&cx)
    }

    #[test]
    fn shared_blob_layout_is_judged_per_repo_and_orphans_go() {
        let d = std::env::temp_dir().join(format!("dr-hf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let hub = d.join("hub");
        fs::create_dir_all(hub.join("blobs")).unwrap();
        fs::write(hub.join("blobs/.huggingface-shared-blobs"), "1\n").unwrap();
        repo(&hub, "models--a--fresh", "aa11", 1);
        repo(&hub, "models--b--stale", "bb22", 90);
        // A deleted repo's content: no link resolves to it.
        file(&hub.join("blobs/cc/cc33"), 64, 10);
        file(&hub.join("blobs/cc/cc33.refs"), 1, 10);
        // Someone read the sidecar just now: atime only, not use of the content.
        let _ = fs::read(hub.join("blobs/cc/cc33.refs"));
        {
            let mt = (now() - 10 * DAY) as libc::time_t;
            let ts = [libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW }, libc::timespec { tv_sec: mt, tv_nsec: 0 }];
            let c = std::ffi::CString::new(hub.join("blobs/cc/cc33.refs").as_os_str().as_encoded_bytes()).unwrap();
            unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) };
        }
        // A fresh orphan (mid-download): kept.
        file(&hub.join("blobs/dd/dd44"), 64, 0);

        let m = with_cx(&d, |cx| pass(&hub, 45, cx, false));
        assert_eq!(m.idle_repos, vec!["models--b--stale".to_string()]);
        assert_eq!(m.orphans, 2);
        assert!(m.bytes >= 128 << 10, "stale repo + one orphan, got {}", m.bytes);

        let r = with_cx(&d, |cx| pass(&hub, 45, cx, true));
        assert!(r.bytes >= 128 << 10);
        assert!(hub.join("models--a--fresh").exists());
        assert!(hub.join("blobs/aa/aa11").exists() && hub.join("blobs/aa/aa11.refs").exists());
        assert!(!hub.join("models--b--stale").exists());
        assert!(!hub.join("blobs/bb/bb22").exists() && !hub.join("blobs/bb/bb22.refs").exists());
        assert!(!hub.join("blobs/cc/cc33").exists() && !hub.join("blobs/cc/cc33.refs").exists());
        assert!(hub.join("blobs/dd/dd44").exists());
        assert!(hub.join("blobs/.huggingface-shared-blobs").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn content_shared_by_a_live_repo_stays() {
        let d = std::env::temp_dir().join(format!("dr-hf2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let hub = d.join("hub");
        repo(&hub, "models--b--stale", "bb22", 90);
        // A fresh repo linking the same content.
        let snap = hub.join("models--a--fresh/snapshots/r");
        fs::create_dir_all(&snap).unwrap();
        symlink("../../../blobs/bb/bb22", snap.join("w.bin")).unwrap();
        // the shared blob's use stays old; the fresh repo's dir is new
        let r = with_cx(&d, |cx| pass(&hub, 45, cx, true));
        assert!(!hub.join("models--b--stale").exists());
        assert!(hub.join("blobs/bb/bb22").exists(), "still linked by a kept repo");
        let _ = fs::remove_dir_all(&d);
        let _ = r;
    }

    #[test]
    fn standard_layout_unlinked_blob_in_repo_is_an_orphan() {
        let d = std::env::temp_dir().join(format!("dr-hf3-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let hub = d.join("hub");
        let r = hub.join("models--x--y");
        file(&r.join("blobs/live"), 8, 1);
        file(&r.join("blobs/stale-rev"), 8, 10);
        fs::create_dir_all(r.join("snapshots/s")).unwrap();
        symlink("../../blobs/live", r.join("snapshots/s/f")).unwrap();
        let p = with_cx(&d, |cx| pass(&hub, 45, cx, true));
        assert_eq!(p.orphans, 1);
        assert!(r.join("blobs/live").exists());
        assert!(!r.join("blobs/stale-rev").exists());
        let _ = fs::remove_dir_all(&d);
    }
}
