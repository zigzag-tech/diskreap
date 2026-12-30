//! Everything that differs between Linux, macOS and Windows lives here; the
//! rest of diskreap is one code path for all three.

use std::fs::{FileType, Metadata};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

fn secs(t: std::io::Result<std::time::SystemTime>) -> i64 {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn mtime(m: &Metadata) -> i64 {
    secs(m.modified())
}

pub fn atime(m: &Metadata) -> i64 {
    secs(m.accessed())
}

/// "Last used": a FILE's atime counts; a directory's does not — listing it
/// (as this scan does) moves it.
pub fn last_use(m: &Metadata) -> i64 {
    if m.is_dir() {
        mtime(m)
    } else {
        atime(m).max(mtime(m))
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .expect("neither HOME nor USERPROFILE is set")
}

/// canonicalize without the Windows `\\?\` prefix.
pub fn canon(p: &Path) -> PathBuf {
    let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if cfg!(windows) {
        let s = c.to_string_lossy();
        if let Some(r) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(r);
        }
    }
    c
}

/// The OS never answered an open and diskreap gave up on it (`open`), or macOS privacy
/// protection refused it (EPERM; an ordinary permission failure is EACCES). Unlike "absent",
/// this says nothing about what the file holds.
pub fn blocked(e: &std::io::Error) -> bool {
    let c = e.raw_os_error();
    cfg!(unix) && (c == Some(EINTR) || (cfg!(target_os = "macos") && c == Some(1)))
}
const EINTR: i32 = 4;

/// Open a file for reading, giving up when the OS will not answer. macOS holds an open that
/// needs a privacy approval (a removable volume, Documents) for some seconds and then
/// interrupts it; `File::open` retries that forever, and the hourly run hung on one file
/// for hours, holding its lock (2026-12-29). One such wait is enough: the rest of
/// that disk (on home's own disk: that folder) is then refused at once for ten minutes.
pub fn open(p: &Path) -> std::io::Result<std::fs::File> {
    open_with(p, 0)
}

pub fn read_to_string(p: &Path) -> std::io::Result<String> {
    let mut s = String::new();
    std::io::Read::read_to_string(&mut open(p)?, &mut s)?;
    Ok(s)
}

pub fn read(p: &Path) -> std::io::Result<Vec<u8>> {
    let mut v = Vec::new();
    std::io::Read::read_to_end(&mut open(p)?, &mut v)?;
    Ok(v)
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    pub fn alloc(m: &Metadata) -> u64 {
        m.blocks() * 512
    }
    pub fn dev(m: &Metadata) -> u64 {
        m.dev()
    }
    pub fn hardlink_key(m: &Metadata) -> Option<(u64, u64)> {
        (!m.is_dir() && m.nlink() > 1).then(|| (m.dev(), m.ino()))
    }
    pub fn is_special(ft: &FileType) -> bool {
        ft.is_socket() || ft.is_fifo()
    }
    pub fn owned_by_me(m: &Metadata) -> bool {
        m.uid() == unsafe { libc::geteuid() }
    }
    pub fn uid(m: &Metadata) -> u32 {
        m.uid()
    }
    pub fn is_privileged() -> bool {
        unsafe { libc::geteuid() == 0 }
    }
    /// Run (and spawn every git child) at background priority: nice 10 and, on Linux, the
    /// idle I/O class. A scan is never urgent; an interactive `diskreap scan` on an already
    /// overloaded host otherwise competes at full priority (load 84 on a 6-core tower,
    /// 2026-12-02). Children inherit both. Best effort: a refusal changes nothing else.
    pub fn background() {
        unsafe {
            if libc::getpriority(libc::PRIO_PROCESS, 0) < 10 {
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            }
            #[cfg(target_os = "linux")]
            {
                // IOPRIO_WHO_PROCESS = 1, IOPRIO_CLASS_IDLE = 3 << IOPRIO_CLASS_SHIFT (13).
                libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
            }
        }
    }
    /// How long one open may wait before `interrupted` ends it.
    const PATIENCE: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 2 } else { 10 });

    /// Run a blocking call that a signal ends (EINTR) once it has waited `PATIENCE`. macOS
    /// interrupts most opens it will not answer by itself after some seconds, but not all: one
    /// waited 17 minutes until a debugger's signal ended it (2026-12-29).
    fn interrupted<T>(call: impl FnOnce() -> T) -> T {
        use std::sync::{Mutex, Once};
        use std::time::{Duration, Instant};
        static WAITING: Mutex<Vec<(usize, Instant)>> = Mutex::new(Vec::new());
        static START: Once = Once::new();
        extern "C" fn wake(_: libc::c_int) {}
        START.call_once(|| {
            // SAFETY: an empty handler; without SA_RESTART the blocked call returns EINTR.
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = wake as *const () as usize;
                libc::sigaction(libc::SIGUSR2, &sa, std::ptr::null_mut());
            }
            std::thread::spawn(|| loop {
                std::thread::sleep(Duration::from_millis(500));
                // Under the lock a listed thread is still inside `interrupted`, so it is alive.
                for (t, since) in WAITING.lock().unwrap().iter() {
                    if since.elapsed() >= PATIENCE {
                        unsafe { libc::pthread_kill(*t as libc::pthread_t, libc::SIGUSR2) };
                    }
                }
            });
        });
        let me = unsafe { libc::pthread_self() } as usize;
        WAITING.lock().unwrap().push((me, Instant::now()));
        let r = call();
        WAITING.lock().unwrap().retain(|w| w.0 != me);
        r
    }

    /// Run one open of `p`, giving up as `open` describes. `folder`: what else is refused
    /// with it on home's own disk (elsewhere the whole disk is).
    fn answered<T>(p: &Path, folder: Option<&Path>, mut call: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};
        static GIVEN_UP: Mutex<Vec<(u64, Option<PathBuf>, Instant)>> = Mutex::new(Vec::new());
        let gave_up = || std::io::Error::from_raw_os_error(libc::EINTR);
        let area = || {
            let d = std::fs::metadata(p).ok()?.dev();
            let on_home = std::fs::metadata(home()).is_ok_and(|h| h.dev() == d);
            Some((d, if on_home { folder.map(Path::to_path_buf) } else { None }))
        };
        {
            let mut g = GIVEN_UP.lock().unwrap();
            g.retain(|x| x.2.elapsed() < Duration::from_secs(600));
            let known = !g.is_empty();
            drop(g); // stat outside the lock: the walk's threads share it
            if known {
                if let Some((d, f)) = area() {
                    if GIVEN_UP.lock().unwrap().iter().any(|x| x.0 == d && x.1 == f) {
                        return Err(gave_up());
                    }
                }
            }
        }
        let start = Instant::now();
        loop {
            let e = match interrupted(&mut call) {
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => e,
                r => return r,
            };
            // A stray signal interrupts at once; the OS giving up takes seconds.
            if start.elapsed() >= Duration::from_secs(1) {
                // An hourly run without the approval meets hundreds of private folders.
                static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                match SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                    _ if start.elapsed() >= PATIENCE => eprintln!("diskreap: gave up opening {}: no answer in {} s", p.display(), PATIENCE.as_secs()),
                    0..=2 => eprintln!("diskreap: gave up opening {}: the system did not answer{}", p.display(),
                        if cfg!(target_os = "macos") { " (privacy approval pending? add diskreap to Full Disk Access)" } else { "" }),
                    3 => eprintln!("diskreap: more places did not answer; not listing them"),
                    _ => {}
                }
                if let Some((d, f)) = area() {
                    GIVEN_UP.lock().unwrap().push((d, f, Instant::now()));
                }
                return Err(e);
            }
        }
    }
    /// `open` with extra flags (O_NOATIME).
    pub fn open_with(p: &Path, flags: i32) -> std::io::Result<std::fs::File> {
        use std::os::unix::{ffi::OsStrExt, io::FromRawFd};
        let c = std::ffi::CString::new(p.as_os_str().as_bytes())?;
        answered(p, p.parent(), || {
            // SAFETY: `c` is NUL-terminated and outlives the call; the fd is ours alone.
            let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC | flags) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(unsafe { std::fs::File::from_raw_fd(fd) })
        })
    }
    /// List a directory, giving up like `open`.
    pub fn read_dir(p: impl AsRef<Path>) -> std::io::Result<std::fs::ReadDir> {
        let p = p.as_ref();
        answered(p, Some(p), || std::fs::read_dir(p))
    }
    /// Never download on open. An iCloud item that is not on this disk ("dataless") blocks
    /// `open` until its content arrives, which can be never: one such folder held the hourly
    /// run, and its lock, for three days (2026-12-29). With this it is read as it is, using no
    /// local space. Every call and every git child is covered; best effort like `background`.
    pub fn no_downloads() {
        #[cfg(target_os = "macos")]
        {
            extern "C" {
                fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
            }
            // IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES = 3, IOPOL_SCOPE_PROCESS = 0,
            // IOPOL_MATERIALIZE_DATALESS_FILES_OFF = 1.
            if unsafe { setiopolicy_np(3, 0, 1) } != 0 {
                eprintln!("diskreap: iCloud items may be downloaded: {}", std::io::Error::last_os_error());
            }
        }
    }
    /// Directories: u+rwx so they can be listed and emptied (sealed release
    /// copies are chmod a-w). Files need nothing on Unix.
    pub fn make_removable(p: &Path, m: &Metadata) -> std::io::Result<()> {
        if m.is_dir() && m.mode() & 0o700 != 0o700 {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m.mode() | 0o700))?;
        }
        Ok(())
    }
    /// True for a RAM-backed filesystem (tmpfs, ramfs): what it holds costs memory.
    #[cfg(target_os = "linux")]
    pub fn is_ram_fs(p: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return false };
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
            return false;
        }
        #[allow(clippy::unnecessary_cast)]
        let t = s.f_type as i64;
        t == 0x0102_1994 || t == 0x8584_58f6 // TMPFS_MAGIC, RAMFS_MAGIC
    }
    #[cfg(not(target_os = "linux"))]
    pub fn is_ram_fs(_p: &Path) -> bool {
        false
    }
    pub fn fs_space(p: &Path) -> Option<(u64, u64)> {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)] // field types differ across Unixes
        let f = s.f_frsize as u64;
        #[allow(clippy::unnecessary_cast)]
        Some((s.f_blocks as u64 * f, s.f_bavail as u64 * f))
    }
    pub fn hostname() -> String {
        let mut buf = [0u8; 256];
        if unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } == 0 {
            let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            return String::from_utf8_lossy(&buf[..n]).into_owned();
        }
        "unknown".into()
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    pub fn open_with(p: &Path, _flags: i32) -> std::io::Result<std::fs::File> {
        std::fs::File::open(p)
    }
    pub fn read_dir(p: impl AsRef<Path>) -> std::io::Result<std::fs::ReadDir> {
        std::fs::read_dir(p)
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            avail: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }

    /// NTFS reports logical size; good enough for estimates (df-style
    /// measurement is what `clean` reports as freed).
    pub fn alloc(m: &Metadata) -> u64 {
        m.len()
    }
    /// The walker never follows reparse points (junctions, symlinks, mounted
    /// folders), so it cannot leave the volume; there is no device id to compare.
    pub fn dev(_: &Metadata) -> u64 {
        0
    }
    pub fn hardlink_key(_: &Metadata) -> Option<(u64, u64)> {
        None
    }
    pub fn is_special(_: &FileType) -> bool {
        false
    }
    pub fn owned_by_me(_: &Metadata) -> bool {
        true // per-user temp dir: everything in it is ours
    }
    pub fn uid(_: &Metadata) -> u32 {
        0
    }
    pub fn is_privileged() -> bool {
        false
    }
    pub fn background() {}
    pub fn no_downloads() {}
    /// Read-only attribute blocks deletion of files on Windows.
    pub fn make_removable(p: &Path, m: &Metadata) -> std::io::Result<()> {
        let mut perm = m.permissions();
        if perm.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            std::fs::set_permissions(p, perm)?;
        }
        Ok(())
    }
    pub fn is_ram_fs(_p: &Path) -> bool {
        false
    }
    pub fn fs_space(p: &Path) -> Option<(u64, u64)> {
        use std::os::windows::ffi::OsStrExt;
        let w: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        (unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } != 0)
            .then_some((total, avail))
    }
    pub fn hostname() -> String {
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into())
    }
}

pub use imp::*;

#[cfg(all(test, unix))]
mod open_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A real open that never completes (a FIFO without a writer) and that nothing interrupts.
    #[test]
    fn an_open_the_system_never_answers_is_given_up() {
        let d = std::env::temp_dir().join(format!("dr-blocked-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("fifo");
        let c = std::ffi::CString::new(f.to_str().unwrap()).unwrap();
        std::fs::write(d.join("plain"), "x").unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let s = Instant::now();
        let e = open(&f).unwrap_err();
        assert!(blocked(&e), "{e}");
        assert!(s.elapsed() >= Duration::from_secs(1), "a stray signal alone is not a refusal");
        // The same area is refused at once, without waiting again; elsewhere still opens.
        let s = Instant::now();
        assert!(blocked(&open(&d.join("plain")).unwrap_err()));
        assert!(s.elapsed() < Duration::from_millis(200));
        assert!(blocked(&read_dir(&d).unwrap_err()), "nor is it listed");
        assert!(!blocked(&open(Path::new("/nonexistent/x")).unwrap_err()), "absent is not blocked");
        assert!(open(Path::new("/dev/null")).is_ok());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
