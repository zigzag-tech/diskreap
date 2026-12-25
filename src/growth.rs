//! `diskreap growth`: what is filling the disk.
//!
//! A snapshot is the size of every directory down to SNAP_DEPTH below a root (hardlinks
//! counted once, other mounts skipped: the same hang-proof walk as `du`), plus free space.
//! `auto` saves one for `$HOME` every hour while a disk is low and every SNAP_EVERY_OK
//! otherwise; `growth` takes a fresh one and compares it with the newest snapshot at least
//! `--since` old. The list keeps the most specific growers: a directory whose growth is
//! mostly one child's is shown as that child.
//!
//! Why snapshots and not ctime scans (2026-12-24, zz-tower2): `find -cmin` over the disk
//! took minutes per pass and counted every rewrite as growth (a Postgres database churning
//! in place looked like 2.8 GB of new data). A size diff answers "what grew" directly.
//! The write sampler (Linux, /proc/<pid>/io) names who is writing right now.

use crate::mounts;
use crate::util::{self, human, now};
use crate::walk;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Directories recorded per snapshot: `~/histo/.cache/reconstruction/<episode>` is depth 4.
pub const SNAP_DEPTH: usize = 4;
/// Smaller directories are not recorded (a new one shows as growth from zero).
pub const SNAP_MIN_BYTES: u64 = 16 << 20;
/// Without disk pressure, `auto` snapshots this often.
pub const SNAP_EVERY_OK: i64 = 6 * 3600;
/// Snapshots older than this are deleted.
const KEEP_SECS: i64 = 7 * util::DAY;
/// A grower whose child explains this share of its growth is shown as the child.
const CHILD_SHARE: f64 = 0.75;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Snapshot {
    pub t: i64,
    pub root: String,
    pub total: u64,
    pub avail: u64,
    /// Directory → allocated bytes (depth 1..=SNAP_DEPTH, ≥ SNAP_MIN_BYTES).
    pub dirs: BTreeMap<String, u64>,
    /// The root's own allocated total.
    pub bytes: u64,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Grower {
    pub path: String,
    pub delta: i64,
    pub now: u64,
}

fn dir_for(root: &Path) -> PathBuf {
    let key: String = root
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    util::state_dir().join("growth").join(if key.is_empty() { "_".into() } else { key })
}

pub fn take(root: &Path) -> Snapshot {
    let ms = mounts::list();
    let w = walk::walk(
        walk::Opts {
            skip: mounts::below(&ms, root),
            root: root.to_path_buf(),
            size_all: true,
            report_depth: SNAP_DEPTH,
            max_depth: None,
            stall: Duration::from_secs(15),
            threads: 16,
        },
        Box::new(crate::rules::Rules { quick: false }),
    );
    let (total, avail) = util::fs_space(root).unwrap_or((0, 0));
    Snapshot {
        t: now(),
        root: root.to_string_lossy().into_owned(),
        total,
        avail,
        dirs: w
            .nodes
            .iter()
            .filter(|n| n.1 >= 1 && n.2 >= SNAP_MIN_BYTES)
            .map(|n| (n.0.to_string_lossy().into_owned(), n.2))
            .collect(),
        bytes: w.total,
    }
}

pub fn save(s: &Snapshot) {
    let d = dir_for(Path::new(&s.root));
    let _ = std::fs::create_dir_all(&d);
    let p = d.join(format!("{}.json", s.t));
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::to_vec(s).unwrap()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
    for (t, f) in list(Path::new(&s.root)) {
        if s.t - t > KEEP_SECS {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// Saved snapshots of `root`, oldest first: (time, file).
fn list(root: &Path) -> Vec<(i64, PathBuf)> {
    let mut v: Vec<(i64, PathBuf)> = std::fs::read_dir(dir_for(root))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            Some((n.strip_suffix(".json")?.parse().ok()?, e.path()))
        })
        .collect();
    v.sort();
    v
}

fn load(f: &Path) -> Option<Snapshot> {
    serde_json::from_slice(&std::fs::read(f).ok()?).ok()
}

/// Newest saved snapshot taken at or before `t` (else the oldest one, if any).
pub fn baseline(root: &Path, t: i64) -> Option<Snapshot> {
    let v = list(root);
    let pick = v.iter().rev().find(|(at, _)| *at <= t).or(v.first())?;
    load(&pick.1)
}

/// Time of the newest saved snapshot of `root`.
pub fn last_at(root: &Path) -> Option<i64> {
    list(root).last().map(|x| x.0)
}

/// Should `auto` snapshot `root` now? Every run under pressure, else every SNAP_EVERY_OK.
pub fn due(root: &Path, pressured: bool) -> bool {
    match last_at(root) {
        None => true,
        Some(t) => now() - t >= if pressured { 50 * 60 } else { SNAP_EVERY_OK },
    }
}

/// Directories that grew from `old` to `new`, shown at the most specific level: a directory
/// whose growth one listed child explains (≥ CHILD_SHARE) is dropped for that child.
pub fn growers(old: &Snapshot, new: &Snapshot, min_delta: i64) -> Vec<Grower> {
    let mut v: Vec<Grower> = new
        .dirs
        .iter()
        .map(|(p, b)| Grower {
            path: p.clone(),
            delta: *b as i64 - *old.dirs.get(p).unwrap_or(&0) as i64,
            now: *b,
        })
        .filter(|g| g.delta >= min_delta)
        .collect();
    let specific: Vec<bool> = v
        .iter()
        .map(|g| {
            let pre = format!("{}/", g.path);
            !v.iter().any(|c| c.path.starts_with(&pre) && c.delta as f64 >= g.delta as f64 * CHILD_SHARE)
        })
        .collect();
    let mut i = 0;
    v.retain(|_| {
        i += 1;
        specific[i - 1]
    });
    v.sort_by(|a, b| b.delta.cmp(&a.delta));
    v
}

/// Directories that shrank (deleted or cleaned), largest first; children of a listed
/// shrinker are folded into it the same way.
pub fn shrinkers(old: &Snapshot, new: &Snapshot, min_delta: i64) -> Vec<Grower> {
    growers(new, old, min_delta)
        .into_iter()
        .map(|g| Grower { delta: -g.delta, now: *new.dirs.get(&g.path).unwrap_or(&0), ..g })
        .collect()
}

#[derive(Serialize, Debug)]
pub struct Writer {
    pub pid: u32,
    pub comm: String,
    pub cwd: String,
    pub bytes_per_s: u64,
}

/// Processes writing the most over `secs` (Linux: write_bytes in /proc/<pid>/io, which
/// counts bytes sent to storage). Only processes we may inspect; run with sudo for all.
pub fn writers(secs: u64) -> Vec<Writer> {
    fn sample() -> BTreeMap<u32, u64> {
        let mut m = BTreeMap::new();
        for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
            let Ok(io) = std::fs::read_to_string(e.path().join("io")) else { continue };
            if let Some(w) = io.lines().find_map(|l| l.strip_prefix("write_bytes:")) {
                m.insert(pid, w.trim().parse().unwrap_or(0));
            }
        }
        m
    }
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    let a = sample();
    std::thread::sleep(Duration::from_secs(secs));
    let b = sample();
    let mut v: Vec<Writer> = b
        .iter()
        .filter_map(|(pid, w)| {
            let d = w.saturating_sub(*a.get(pid)?);
            (d > 0).then(|| Writer {
                pid: *pid,
                comm: std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().into(),
                cwd: std::fs::read_link(format!("/proc/{pid}/cwd")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                bytes_per_s: d / secs.max(1),
            })
        })
        .collect();
    v.sort_by(|x, y| y.bytes_per_s.cmp(&x.bytes_per_s));
    v.truncate(8);
    v
}

fn span(secs: i64) -> String {
    if secs >= 2 * util::DAY {
        format!("{}d", secs / util::DAY)
    } else if secs >= 3600 {
        format!("{:.1}h", secs as f64 / 3600.0)
    } else {
        format!("{}m", secs / 60)
    }
}

/// "--since 6h" → seconds.
pub fn parse_span(s: &str) -> Option<i64> {
    let s = s.trim();
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = n.parse().ok()?;
    Some(n * match unit {
        "m" => 60,
        "h" => 3600,
        "d" => util::DAY,
        _ => return None,
    })
}

/// One line for the session hook: the fastest grower between the two newest snapshots
/// at least 30 minutes apart. Reads saved snapshots only (no walk).
pub fn hook_line(root: &Path) -> Option<String> {
    let v = list(root);
    let (t1, f1) = v.last()?;
    let (_, f0) = v.iter().rev().find(|(t, _)| t1 - t >= 30 * 60)?;
    let (old, new) = (load(f0)?, load(f1)?);
    let g = growers(&old, &new, 256 << 20).into_iter().next()?;
    Some(format!(
        "Fastest growth: {} +{} in {} (`diskreap growth` for more).",
        g.path,
        human(g.delta as u64),
        span(new.t - old.t)
    ))
}

pub fn run(root: PathBuf, since: i64, top: usize, procs: bool, json: bool) {
    let base = baseline(&root, now() - since);
    let new = take(&root);
    save(&new);
    let w = if procs { writers(3) } else { Vec::new() };
    let Some(old) = base else {
        if json {
            println!("{}", serde_json::json!({"root": new.root, "baseline": null, "writers": w}));
        } else {
            println!("first snapshot of {} saved ({}); run `diskreap growth` again later to compare", new.root, human(new.bytes));
            print_writers(&w);
        }
        return;
    };
    let min = (64 << 20) as i64;
    let g = growers(&old, &new, min);
    let s = shrinkers(&old, &new, min);
    if json {
        println!(
            "{}",
            serde_json::json!({
                "root": new.root, "from": old.t, "to": new.t,
                "bytes_delta": new.bytes as i64 - old.bytes as i64,
                "avail_delta": new.avail as i64 - old.avail as i64,
                "grew": g.iter().take(top).collect::<Vec<_>>(),
                "shrank": s.iter().take(top).collect::<Vec<_>>(),
                "writers": w,
            })
        );
        return;
    }
    let signed = |d: i64| format!("{}{}", if d < 0 { "-" } else { "+" }, human(d.unsigned_abs()));
    println!(
        "{}: {} in the last {} (since {}); free space {} (whole filesystem, now {})",
        new.root,
        signed(new.bytes as i64 - old.bytes as i64),
        span(new.t - old.t),
        util::ago(old.t),
        signed(new.avail as i64 - old.avail as i64),
        human(new.avail)
    );
    if g.is_empty() {
        println!("\nnothing grew by more than {}", human(min as u64));
    } else {
        println!("\nGREW (most specific directory, depth ≤ {SNAP_DEPTH}):");
        for x in g.iter().take(top) {
            println!("  {:>9}  {}  (now {})", signed(x.delta), x.path, human(x.now));
        }
    }
    if !s.is_empty() {
        println!("\nSHRANK:");
        for x in s.iter().take(top.min(8)) {
            println!("  {:>9}  {}", signed(x.delta), x.path);
        }
    }
    print_writers(&w);
}

fn print_writers(w: &[Writer]) {
    if w.is_empty() {
        return;
    }
    println!("\nWRITING NOW (3 s sample of processes you may inspect; sudo for all):");
    for x in w {
        println!("  {:>8}/s  {:>7}  {:<16} {}", human(x.bytes_per_s), x.pid, x.comm, x.cwd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(t: i64, dirs: &[(&str, u64)]) -> Snapshot {
        Snapshot {
            t,
            root: "/h".into(),
            total: 0,
            avail: 0,
            bytes: dirs.iter().map(|d| d.1).sum(),
            dirs: dirs.iter().map(|(p, b)| (p.to_string(), *b)).collect(),
        }
    }

    #[test]
    fn growth_is_shown_at_the_most_specific_directory() {
        const M: u64 = 1 << 20;
        let old = snap(0, &[("/h/a", 100 * M), ("/h/a/b", 50 * M), ("/h/a/b/c", 10 * M), ("/h/x", 500 * M)]);
        let new = snap(1, &[("/h/a", 1100 * M), ("/h/a/b", 1040 * M), ("/h/a/b/c", 1000 * M), ("/h/x", 500 * M), ("/h/n", 300 * M)]);
        let g = growers(&old, &new, (64 * M) as i64);
        let paths: Vec<&str> = g.iter().map(|x| x.path.as_str()).collect();
        // a and a/b grew because of a/b/c; /h/n is new (growth from zero); /h/x did not change.
        assert_eq!(paths, vec!["/h/a/b/c", "/h/n"]);
        assert_eq!(g[0].delta, (990 * M) as i64);
    }

    #[test]
    fn a_parent_with_several_growing_children_stays() {
        const M: u64 = 1 << 20;
        let old = snap(0, &[("/h/a", 0), ("/h/a/b", 0), ("/h/a/c", 0)]);
        let new = snap(1, &[("/h/a", 1000 * M), ("/h/a/b", 500 * M), ("/h/a/c", 500 * M)]);
        let paths: Vec<String> = growers(&old, &new, 1).into_iter().map(|g| g.path).collect();
        assert_eq!(paths, vec!["/h/a", "/h/a/b", "/h/a/c"]);
    }

    #[test]
    fn shrinkers_mirror_growers() {
        const M: u64 = 1 << 20;
        let old = snap(0, &[("/h/a", 900 * M), ("/h/a/b", 800 * M)]);
        let new = snap(1, &[("/h/a", 100 * M)]);
        let s = shrinkers(&old, &new, 1);
        assert_eq!(s[0].path, "/h/a/b");
        assert_eq!(s[0].delta, -((800 * M) as i64));
    }

    #[test]
    fn spans_parse() {
        assert_eq!(parse_span("6h"), Some(6 * 3600));
        assert_eq!(parse_span("30m"), Some(1800));
        assert_eq!(parse_span("2d"), Some(2 * 86400));
        assert_eq!(parse_span("6"), None);
        assert_eq!(parse_span("h"), None);
    }
}
