//! Append-only text streams beyond `*.log`: event journals, `*.jsonl` run records, `nohup.out`.
//!
//! The `log` rule compresses `*.log` by name. A large file with any other name is compressed
//! only on evidence that it is an append-only stream of records, read from the file itself
//! and from where it lives (design note: docs/design-20261202-zero-reclaimable.md):
//!
//! - **text records at both ends**: a 64 KiB sample from the head and one from the tail hold
//!   no NUL byte, are valid UTF-8, and hold at least [`MIN_LINES`] lines each. Binary formats
//!   (SQLite and its WAL/journal, LMDB, parquet, archives, model weights) fail on NUL bytes;
//!   readers that seek by byte offset into structure are binary-format readers.
//! - **time-stamped records**: at least 80% of the sampled lines at EACH end carry a
//!   timestamp (ISO date, clock time, or a 10/13-digit epoch). That is what an appender
//!   writes; a dataset, source file or document does not look like this at both ends.
//! - **a complete last record**: the file ends with `\n` (nothing is mid-write).
//! - **not a database or data table by name** ([`EXCLUDED_SUFFIXES`]), not already compressed.
//! - **not app-owned state**: nothing under a dot-directory below `$HOME` (`~/.config`,
//!   `~/.local/state`, …) and nothing inside a git checkout. An app may replay its own
//!   journal by path; that is the owner's call (the reclaim-ledger follow-up). `*.log` there
//!   keeps the old rule.
//!
//! Then the `log` rule's gates apply as for any log, with a 7x longer idle horizon: not open,
//! not referenced by a service, not tracked, at least the size threshold, unwritten AND
//! unread (atime) for the horizon. `.diskreap-keep` and `protect_paths` hold as everywhere.
//! The sample is read with O_NOATIME so the scan does not make the file look used.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Bytes sampled at each end of the file.
const SAMPLE: u64 = 64 << 10;
/// Complete lines each sample must hold.
pub const MIN_LINES: usize = 16;
/// The idle horizon of a stream is this many times the level's log horizon.
pub const HORIZON_FACTOR: i64 = 7;

/// Names that say "database, index or data table", whatever the content looks like.
pub const EXCLUDED_SUFFIXES: &[&str] = &[
    ".db", ".sqlite", ".sqlite3", ".db3", "-wal", "-shm", "-journal", ".wal", ".ldb", ".mdb",
    ".lmdb", ".idx", ".pack", ".csv", ".tsv", ".parquet", ".arrow", ".feather", ".npy", ".h5",
    ".lock", ".pid", ".swp", ".tmp", ".part", ".partial", ".incomplete", ".crdownload",
    ".zst", ".gz", ".xz", ".bz2", ".zip", ".tar", ".7z",
];

/// Names a quick scan looks at (it stats only these); a full scan considers any name.
const QUICK_HINTS: &[&str] = &[".jsonl", ".ndjson", ".out", ".err", ".txt", ".trace", ".events"];

pub fn excluded_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    EXCLUDED_SUFFIXES.iter().any(|s| n.ends_with(s) || n.contains(&format!("{s}.")))
}

/// Should the walker stat this file as a possible stream?
pub fn interesting(name: &str, quick: bool) -> bool {
    if excluded_name(name) {
        return false;
    }
    !quick || {
        let n = name.to_ascii_lowercase();
        QUICK_HINTS.iter().any(|h| n.ends_with(h))
    }
}

/// Where the file lives allows the stream rule: not below a dot-dir of `$HOME`, not in a repo.
pub fn placement(p: &Path, home: &Path) -> Result<(), String> {
    let rel = p.strip_prefix(home).map_err(|_| "outside $HOME".to_string())?;
    let parent = rel.parent().unwrap_or(Path::new(""));
    if let Some(c) = parent.components().find(|c| c.as_os_str().to_string_lossy().starts_with('.')) {
        return Err(format!(
            "inside {} (an app's own dir): only *.log is compressed there",
            c.as_os_str().to_string_lossy()
        ));
    }
    if crate::git::toplevel(p.parent().unwrap_or(p)).is_some() {
        return Err("inside a git checkout: only *.log is compressed there".into());
    }
    Ok(())
}

fn open_noatime(p: &Path) -> std::io::Result<File> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOATIME needs ownership; fall back to a plain open (only our own files get here).
        if let Ok(f) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOATIME).open(p) {
            return Ok(f);
        }
    }
    File::open(p)
}

fn timestamped(line: &str) -> bool {
    let b = line.as_bytes();
    let d = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    for i in 0..b.len().min(256) {
        // 2026-12-02 / 2026/12/02
        if (0..4).all(|k| d(i + k)) && matches!(b.get(i + 4), Some(b'-' | b'/')) && d(i + 5) && d(i + 6) {
            return true;
        }
        // 12:34:56
        if d(i) && d(i + 1) && b.get(i + 2) == Some(&b':') && d(i + 3) && d(i + 4) && b.get(i + 5) == Some(&b':') && d(i + 6) {
            return true;
        }
        // unix epoch seconds or millis (1.0e9 .. 9.9e12), not part of a longer number
        if d(i) && (i == 0 || !d(i - 1)) {
            let n = (i..b.len()).take_while(|&k| d(k)).count();
            if (n == 10 || n == 13) && matches!(b[i], b'1'..=b'9') {
                return true;
            }
        }
    }
    false
}

/// The complete lines of a sample (the first and last partial ones dropped as needed).
fn sample_ok(buf: &[u8], drop_first: bool) -> Result<(), String> {
    if buf.contains(&0) {
        return Err("binary content (NUL bytes)".into());
    }
    // A cut may split a UTF-8 character at either end: trim to line boundaries first.
    let start = if drop_first { buf.iter().position(|&c| c == b'\n').map_or(buf.len(), |i| i + 1) } else { 0 };
    let end = buf.iter().rposition(|&c| c == b'\n').map_or(start, |i| i + 1).max(start);
    let text = std::str::from_utf8(&buf[start..end]).map_err(|_| "not UTF-8 text".to_string())?;
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() < MIN_LINES {
        return Err(format!("fewer than {MIN_LINES} lines per 64 KiB: not a record stream"));
    }
    let stamped = lines.iter().filter(|l| timestamped(l)).count();
    if stamped * 5 < lines.len() * 4 {
        return Err(format!("only {stamped} of {} sampled lines time-stamped: not a record stream", lines.len()));
    }
    Ok(())
}

/// Content evidence that `p` is an append-only stream of time-stamped text records.
pub fn evidence(p: &Path) -> Result<(), String> {
    let mut f = open_noatime(p).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let n = SAMPLE.min(len) as usize;
    let mut head = vec![0u8; n];
    f.read_exact(&mut head).map_err(|e| e.to_string())?;
    for (magic, what) in [
        (&b"SQLite format 3"[..], "an SQLite database"),
        (&[0x28, 0xb5, 0x2f, 0xfd][..], "zstd-compressed"),
        (&[0x1f, 0x8b][..], "gzip-compressed"),
    ] {
        if head.starts_with(magic) {
            return Err(what.into());
        }
    }
    sample_ok(&head, false).map_err(|e| format!("head: {e}"))?;
    let mut tail = vec![0u8; n];
    f.seek(SeekFrom::Start(len - n as u64)).map_err(|e| e.to_string())?;
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;
    if tail.last() != Some(&b'\n') {
        return Err("last record incomplete (no trailing newline): maybe mid-write".into());
    }
    sample_ok(&tail, len > n as u64).map_err(|e| format!("tail: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str, body: &[u8]) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dr-stream-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    fn journal(n: usize) -> Vec<u8> {
        (0..n)
            .map(|i| format!("{{\"ts\":\"2026-12-02T06:{:02}:00Z\",\"event\":\"tick\",\"n\":{i}}}\n", i % 60))
            .collect::<String>()
            .into_bytes()
    }

    #[test]
    fn time_stamped_journal_is_a_stream() {
        assert_eq!(evidence(&tmp("events.jsonl", &journal(20_000))), Ok(()));
        let epoch: String = (0..5000).map(|i| format!("{} INFO worker step {i}\n", 1_796_212_000 + i)).collect();
        assert_eq!(evidence(&tmp("nohup.out", epoch.as_bytes())), Ok(()));
    }

    #[test]
    fn databases_binaries_tables_and_partial_records_are_not() {
        let mut db = b"SQLite format 3\0".to_vec();
        db.extend(journal(100));
        assert!(evidence(&tmp("x.bin", &db)).is_err());
        let mut bin = journal(5000);
        bin[1_000] = 0;
        assert!(evidence(&tmp("weights", &bin)).unwrap_err().contains("NUL"));
        let table: String = (0..5000).map(|i| format!("{i},{},{}\n", i * 3, i % 7)).collect();
        assert!(evidence(&tmp("table.data", table.as_bytes())).unwrap_err().contains("time-stamped"));
        let mut partial = journal(5000);
        partial.extend(b"{\"ts\":\"2026-12-02T0");
        assert!(evidence(&tmp("mid-write.jsonl", &partial)).unwrap_err().contains("incomplete"));
        assert!(evidence(&tmp("tiny.jsonl", &journal(3))).is_err());
    }

    #[test]
    fn names_and_places() {
        for n in ["app.db", "state.sqlite3", "x.db-wal", "db-journal", "data.csv", "a.parquet", "old.jsonl.zst", "x.sqlite.1"] {
            assert!(excluded_name(n), "{n}");
            assert!(!interesting(n, false), "{n}");
        }
        assert!(interesting("events.jsonl", true));
        assert!(!interesting("events", true));
        assert!(interesting("events", false));
        let home = Path::new("/home/u");
        assert!(placement(Path::new("/home/u/.config/app/client/journal.jsonl"), home).is_err());
        assert!(placement(Path::new("/home/u/.local/state/x/events"), home).is_err());
        assert!(placement(Path::new("/nonexistent-dr/run/events.jsonl"), home).is_err());
    }
}
