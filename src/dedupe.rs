//! dedupe (under pressure): identical files inside caches become one copy.
//!
//! Why: on zz-tower2 (2026-12-24) a scan said ~0 B reclaimable while merging identical
//! files by hand freed 39 GiB: render caches copied between git worktrees of one repo
//! (`<worktree>/.cache/...`), an editor's undo history holding the same renders many times,
//! and experiment folders that each copied the previous one's outputs. Nothing was
//! deletable — each copy belonged to a live checkout — but most of the bytes were the same.
//!
//! Where: only directories whose contents are re-derivable by nature, so their writers
//! create files rather than edit them in place: an app cache inside a git checkout that git
//! ignores and does not track (`.cache`, `cache`, `*-cache`), and an unknown
//! `~/.cache/<app>`. Package caches in diskreap's table are left alone (uv and Hugging Face
//! already share content their own way).
//!
//! Which files: regular, ≥ MIN_FILE, ours, not a database/lock/partial by name, unmodified
//! for the build-output horizon (3 d low, 1 d critical), not open or named by any process,
//! no `.diskreap-keep` above it, and the same size, owner and mode as the copy it merges
//! into. A file with other hard links goes only when every link is among the scanned ones
//! (otherwise nothing is freed). Candidates are narrowed by a sample (first and last 64 KiB),
//! then every byte is compared, in the scan too: a sample-only estimate kept planning files
//! that differ mid-file on every hourly run. The clean re-checks a file right before
//! swapping it, and swaps atomically (link or clone to a temp name, then rename over).
//! Merged copies share an inode, so the next scan reads them once.
//!
//! How: a copy-on-write clone (FICLONE) where the filesystem supports it (btrfs, xfs): the
//! two paths stay independent files. Elsewhere (ext4) a hard link: then a later in-place
//! write through one path changes the other too. That is why the rule is limited to
//! caches and to files idle for days, and why it runs only under pressure. Merging changes
//! a file's ctime (link count), never its mtime or atime: a rule that ages by ctime sees a
//! merged file as fresh once (each file is merged once).

use crate::plan::Ctx;
use crate::platform;
use crate::util::{now, DAY};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const MIN_FILE: u64 = 1 << 20;
const SAMPLE: u64 = 64 << 10;

#[derive(Default, Debug)]
pub struct Pass {
    /// Bytes freed (act) or that would be (scan).
    pub bytes: u64,
    /// Files merged into another copy.
    pub files: usize,
    pub scanned_files: usize,
}

#[derive(Clone, Debug)]
struct Ino {
    paths: Vec<PathBuf>,
    dev: u64,
    ino: u64,
    size: u64,
    alloc: u64,
    mode: u32,
    uid: u32,
    mtime: i64,
    nlink: u64,
}

/// Names whose writers edit in place or are mid-write.
fn excluded(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains(".sqlite")
        || n.ends_with(".db")
        || n.contains(".db-")
        || [
            "-wal", "-shm", "-journal", ".wal", ".mdb", ".ldb", ".lock", ".part", ".partial", ".tmp", ".crdownload",
            ".swp", ".pid",
        ]
        .iter()
        .any(|s| n.ends_with(s))
}

#[cfg(unix)]
fn meta(m: &fs::Metadata) -> (u64, u32, u32, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.ino(), m.mode(), m.uid(), m.nlink())
}
#[cfg(not(unix))]
fn meta(_: &fs::Metadata) -> (u64, u32, u32, u64) {
    (0, 0, 0, 0)
}

/// Every eligible inode below `roots`, by (dev, ino).
fn collect(roots: &[PathBuf], cx: &Ctx, idle_days: i64) -> BTreeMap<(u64, u64), Ino> {
    let horizon = now() - idle_days * DAY;
    let mut out: BTreeMap<(u64, u64), Ino> = BTreeMap::new();
    for root in roots {
        let Ok(rm) = fs::symlink_metadata(root) else { continue };
        let dev = platform::dev(&rm);
        let mut stack = vec![root.clone()];
        while let Some(d) = stack.pop() {
            if d.join(".diskreap-keep").exists() {
                continue;
            }
            for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                let Ok(m) = fs::symlink_metadata(&p) else { continue };
                if m.is_dir() {
                    if platform::dev(&m) == dev {
                        stack.push(p);
                    }
                    continue;
                }
                if !m.is_file() || m.len() < MIN_FILE || !platform::owned_by_me(&m) || platform::mtime(&m) > horizon {
                    continue;
                }
                if excluded(&e.file_name().to_string_lossy()) {
                    continue;
                }
                let (ino, mode, uid, nlink) = meta(&m);
                let key = (platform::dev(&m), ino);
                let ent = out.entry(key).or_insert_with(|| Ino {
                    paths: Vec::new(),
                    dev: key.0,
                    ino,
                    size: m.len(),
                    alloc: platform::alloc(&m),
                    mode,
                    uid,
                    mtime: platform::mtime(&m),
                    nlink,
                });
                if !ent.paths.contains(&p) {
                    ent.paths.push(p);
                }
            }
        }
    }
    // A file a process holds or names is not touched, as a copy or as the one kept.
    out.retain(|_, i| i.paths.iter().all(|p| cx.inuse.under(p).is_none()));
    out
}

fn open_noatime(p: &Path) -> std::io::Result<fs::File> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(f) = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOATIME).open(p) {
            return Ok(f);
        }
    }
    fs::File::open(p)
}

/// First and last SAMPLE bytes (the whole file when smaller than two samples).
fn sample(p: &Path, size: u64) -> Option<[u8; 32]> {
    let mut f = open_noatime(p).ok()?;
    let mut buf = Vec::with_capacity((2 * SAMPLE) as usize);
    (&mut f).take(SAMPLE).read_to_end(&mut buf).ok()?;
    if size > 2 * SAMPLE {
        f.seek(SeekFrom::Start(size - SAMPLE)).ok()?;
    }
    f.take(SAMPLE).read_to_end(&mut buf).ok()?;
    Some(crate::sha::sha256(&buf))
}

fn same_bytes(a: &Path, b: &Path) -> bool {
    let (Ok(mut x), Ok(mut y)) = (open_noatime(a), open_noatime(b)) else { return false };
    let (mut bx, mut by) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let n = match x.read(&mut bx) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if y.read_exact(&mut by[..n]).is_err() || bx[..n] != by[..n] {
            return false;
        }
        if n == 0 {
            // Both at EOF: y must have nothing left either.
            return matches!(y.read(&mut by[..1]), Ok(0));
        }
    }
}

/// Is `p` still exactly the file we judged? (`nlink` None: the kept copy, which gains links.)
fn unchanged(p: &Path, i: &Ino, nlink: Option<u64>) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| {
        let (ino, mode, _, n) = meta(&m);
        ino == i.ino && m.len() == i.size && mode == i.mode && nlink.is_none_or(|x| x == n) && platform::mtime(&m) == i.mtime
    })
}

#[cfg(target_os = "linux")]
fn clone_into(src: &Path, tmp: &Path, like: &Ino) -> bool {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    const FICLONE: libc::c_ulong = 0x4004_9409;
    let Ok(s) = fs::File::open(src) else { return false };
    let Ok(d) = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(tmp) else { return false };
    let ok = unsafe { libc::ioctl(d.as_raw_fd(), FICLONE as _, s.as_raw_fd()) } == 0;
    if !ok {
        drop(d);
        let _ = fs::remove_file(tmp);
        return false;
    }
    let _ = fs::set_permissions(tmp, fs::Permissions::from_mode(like.mode & 0o7777));
    let times = [
        libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
        libc::timespec { tv_sec: like.mtime as _, tv_nsec: 0 },
    ];
    unsafe { libc::futimens(d.as_raw_fd(), times.as_ptr()) };
    true
}
#[cfg(not(target_os = "linux"))]
fn clone_into(_: &Path, _: &Path, _: &Ino) -> bool {
    false
}

/// Replace every path of `dup` with `keep`'s content. False when anything changed.
fn merge(keep: &Ino, dup: &Ino) -> bool {
    for (k, p) in dup.paths.iter().enumerate() {
        // Each swap removes one link of the copy.
        let links = Some(dup.nlink - k as u64);
        if !unchanged(p, dup, links) || !unchanged(&keep.paths[0], keep, None) {
            return false;
        }
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let tmp = p.with_file_name(format!(".{name}.diskreap-dedupe"));
        let _ = fs::remove_file(&tmp);
        if !clone_into(&keep.paths[0], &tmp, dup) && fs::hard_link(&keep.paths[0], &tmp).is_err() {
            return false;
        }
        // Last look before the swap: a writer that started since the compare wins.
        if !unchanged(p, dup, links) || fs::rename(&tmp, p).is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
    }
    true
}

/// Find (and with `act`, merge) identical files below `roots`.
pub fn pass(roots: &[PathBuf], cx: &Ctx, act: bool) -> Pass {
    let inos = collect(roots, cx, cx.policy.build_idle_days);
    let mut r = Pass { scanned_files: inos.values().map(|i| i.paths.len()).sum(), ..Default::default() };
    let mut groups: HashMap<(u64, u64, u32, u32), Vec<Ino>> = HashMap::new();
    for i in inos.into_values() {
        groups.entry((i.dev, i.size, i.mode, i.uid)).or_default().push(i);
    }
    for (_, g) in groups.into_iter().filter(|(_, g)| g.len() > 1) {
        let mut by_sample: HashMap<[u8; 32], Vec<Ino>> = HashMap::new();
        for i in g {
            if let Some(h) = sample(&i.paths[0], i.size) {
                by_sample.entry(h).or_default().push(i);
            }
        }
        for (_, mut v) in by_sample.into_iter().filter(|(_, v)| v.len() > 1) {
            // Keep the copy that is already shared most, then the oldest.
            v.sort_by(|a, b| b.nlink.cmp(&a.nlink).then(a.mtime.cmp(&b.mtime)));
            while v.len() > 1 {
                let keep = v.remove(0);
                let mut rest = Vec::new();
                for dup in v {
                    // Freed only when every link of the copy is replaced.
                    let all_links = dup.paths.len() as u64 >= dup.nlink;
                    if !same_bytes(&keep.paths[0], &dup.paths[0]) {
                        rest.push(dup);
                    } else if all_links && (!act || merge(&keep, &dup)) {
                        r.bytes += dup.alloc;
                        r.files += dup.paths.len();
                    }
                }
                v = rest;
            }
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn databases_locks_and_partials_are_never_merged() {
        for n in ["state.sqlite", "x.sqlite-wal", "app.db", "app.db-journal", "q-shm", "a.lock", "f.part", "v.tmp", "a.crdownload"] {
            assert!(excluded(n), "{n}");
        }
        for n in ["frame-0001.png", "master.mp4", "tile.bin", "model.safetensors"] {
            assert!(!excluded(n), "{n}");
        }
    }

    #[test]
    fn byte_compare_sees_a_difference_past_the_samples() {
        let d = std::env::temp_dir().join(format!("diskreap-dedupe-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let mut a = vec![7u8; (3 * SAMPLE) as usize];
        fs::write(d.join("a"), &a).unwrap();
        fs::write(d.join("b"), &a).unwrap();
        a[(SAMPLE + 10) as usize] = 8; // the middle: outside both samples
        fs::write(d.join("c"), &a).unwrap();
        assert_eq!(sample(&d.join("a"), 3 * SAMPLE), sample(&d.join("c"), 3 * SAMPLE));
        assert!(same_bytes(&d.join("a"), &d.join("b")));
        assert!(!same_bytes(&d.join("a"), &d.join("c")));
        fs::write(d.join("short"), &a[..100]).unwrap();
        assert!(!same_bytes(&d.join("a"), &d.join("short")));
        fs::remove_dir_all(&d).unwrap();
    }
}
