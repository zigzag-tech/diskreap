mod act;
mod candidates;
mod execute;
mod feedback;
mod ingress;
mod instructions;
mod git;
mod growth;
mod dedupe;
mod hf;
mod links;
mod models;
mod mounts;
mod plan;
mod platform;
mod procs;
mod rules;
mod serve;
mod sha;
mod spool;
mod stream;
mod util;
mod walk;

use clap::{Parser, Subcommand};
use plan::{home_level, home_target, Level, Plan, ScanOpts};
use std::path::PathBuf;
use util::{ago, fs_space, home, human, now};

/// Hang-proof disk scanner and safe, categorized cleaner.
///
/// Two stages: `scan` (read-only; quick by default, --full for everything)
/// writes a plan; `clean` re-verifies each item and acts only with --apply.
/// `auto` does both when the disk is low (run it from a timer).
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Free space and pressure level. --hook prints only when space is low (for agent session hooks).
    Status {
        #[arg(long)]
        hook: bool,
        #[arg(long)]
        json: bool,
    },
    /// Stage 1: find what can be reclaimed, write the plan. Quick by default.
    Scan {
        /// Complete walk: deep candidates, cold-data report, largest dirs.
        #[arg(long)]
        full: bool,
        /// Policy to judge with (default: from current free space, at least `low`).
        #[arg(long)]
        level: Option<Level>,
        #[arg(long)]
        json: bool,
        /// Show skipped candidates too.
        #[arg(long, short)]
        verbose: bool,
    },
    /// Stage 2: act on the last plan. Dry run unless --apply.
    Clean {
        #[arg(long)]
        apply: bool,
        /// Only these categories: docker, log, tmp, agent-spool, build-output, cache, offloaded, worktree, backup, dedupe.
        #[arg(long = "category", short = 'c')]
        categories: Vec<String>,
        /// Print one JSON result (actions, estimates, measured df gain).
        #[arg(long)]
        json: bool,
    },
    /// Remove ONE report-only path a human approved (supervised mode). Keeps the
    /// safety floor: inside $HOME, not a repository, not in use, not referenced.
    Reap {
        path: PathBuf,
        /// Who approved it and why (recorded in the audit log).
        #[arg(long)]
        approval: String,
        #[arg(long)]
        json: bool,
    },
    /// Timer entry point: if free space is low, quick scan + clean until the
    /// target is reached, escalating to a full scan if needed. Exits 3 (and writes
    /// needs-supervision.json) when $HOME is still critical afterwards.
    Auto {
        #[arg(long)]
        dry_run: bool,
        /// Act even when space is fine (uses the current level's policy).
        #[arg(long)]
        force: bool,
        /// Act only at this pressure level or worse: `critical` for an hourly
        /// guard, `ok` for a daily maintenance run (Ok uses the conservative policy).
        #[arg(long, default_value = "low")]
        min_level: Level,
    },
    /// Serve supervised cleanups to Benchday: scans with instructions, a person's
    /// decisions and comments, confirmed delete/archive, and the rules they teach.
    /// Runs until stopped (a user service: deploy/diskreap-serve.*).
    Serve,
    /// What is filling the disk: directory growth since an earlier snapshot (saved by
    /// `auto`), most specific directory first, plus the processes writing right now.
    Growth {
        /// Root to compare (default $HOME; `/` needs sudo env DISKREAP_ALLOW_ROOT=1).
        path: Option<PathBuf>,
        /// Compare with the newest snapshot at least this old: 30m, 6h, 2d.
        #[arg(long, default_value = "6h")]
        since: String,
        #[arg(long, default_value_t = 15)]
        top: usize,
        /// Skip the 3 s write sample.
        #[arg(long)]
        no_procs: bool,
        #[arg(long)]
        json: bool,
    },
    /// Hang-proof `du`: sizes of PATH's subdirectories, skipping other mounts.
    Du {
        path: Option<PathBuf>,
        #[arg(long, default_value_t = 1)]
        depth: usize,
        #[arg(long, default_value_t = 30)]
        top: usize,
    },
}

const THREADS: usize = 32;

fn main() {
    if platform::is_privileged() && std::env::var_os("DISKREAP_ALLOW_ROOT").is_none() {
        eprintln!("diskreap: refusing to run as root (it cleans the invoking user's files)");
        std::process::exit(2);
    }
    platform::background();
    platform::no_downloads();
    match Cli::parse().cmd {
        Cmd::Status { hook, json } => status(hook, json),
        Cmd::Scan {
            full,
            level,
            json,
            verbose,
        } => {
            let _lock = lock_or_exit("scan.lock");
            let lvl = level.unwrap_or_else(current_level);
            let plan = plan::scan(&ScanOpts {
                full,
                level: lvl,
                root: None,
                threads: THREADS,
                review: true,
            });
            plan.save();
            if json {
                println!("{}", serde_json::to_string_pretty(&plan).unwrap());
            } else {
                print_plan(&plan, verbose);
            }
        }
        Cmd::Clean {
            apply,
            categories,
            json,
        } => {
            let _lock = lock_or_exit("clean.lock");
            let Some(plan) = Plan::load() else {
                eprintln!("no plan yet — run `diskreap scan` first");
                std::process::exit(1);
            };
            if now() - plan.created > 6 * 3600 {
                eprintln!(
                    "plan is {} old — run `diskreap scan` again",
                    ago(plan.created)
                );
                std::process::exit(1);
            }
            let r = act::apply(
                &plan,
                &act::ApplyOpts {
                    apply,
                    categories: &categories,
                    until_avail: None,
                    quiet: json,
                },
            );
            if json {
                println!("{}", serde_json::to_string(&r).unwrap());
            } else if apply {
                println!(
                    "freed {} (df; estimate {})",
                    human(r.freed_df_bytes),
                    human(r.est_bytes)
                );
            } else {
                println!("would free ~{}", human(r.est_bytes));
            }
        }
        Cmd::Reap {
            path,
            approval,
            json,
        } => {
            let _lock = lock_or_exit("clean.lock");
            let r = act::reap_approved(&path, &approval);
            if json {
                println!(
                    "{}",
                    match &r {
                        Ok(b) => serde_json::json!({"path": path, "ok": true, "freed_df_bytes": b}),
                        Err(e) => serde_json::json!({"path": path, "ok": false, "reason": e}),
                    }
                );
            } else {
                match &r {
                    Ok(b) => println!("removed {} (freed {})", path.display(), human(*b)),
                    Err(e) => eprintln!("refused {}: {e}", path.display()),
                }
            }
            if r.is_err() {
                std::process::exit(1);
            }
        }
        Cmd::Auto {
            dry_run,
            force,
            min_level,
        } => auto(dry_run, force, min_level),
        Cmd::Serve => serve::run(),
        Cmd::Growth { path, since, top, no_procs, json } => {
            let Some(secs) = growth::parse_span(&since) else {
                eprintln!("--since takes 30m, 6h or 2d");
                std::process::exit(2);
            };
            let root = path.map(|p| platform::canon(&p)).unwrap_or_else(home);
            growth::run(root, secs, top, !no_procs, json)
        }
        Cmd::Du { path, depth, top } => du(path.unwrap_or_else(home), depth, top),
    }
}

fn lock_or_exit(name: &str) -> std::fs::File {
    util::try_lock(name).unwrap_or_else(|| {
        eprintln!("another diskreap {name} is running");
        std::process::exit(0);
    })
}

fn current_level() -> Level {
    let (t, a) = fs_space(&home()).unwrap_or((0, 0));
    home_level(t, a)
}

fn status(hook: bool, json: bool) {
    let (t, a) = fs_space(&home()).unwrap_or((0, 0));
    let fss = plan::watched_filesystems();
    let worst = fss.iter().map(|f| f.level).max().unwrap_or(home_level(t, a));
    if json {
        // Top-level numbers stay $HOME's filesystem; `level` is the worst watched one.
        println!(
            "{}",
            serde_json::json!({
                "host": util::hostname(), "home": home(), "total_bytes": t, "avail_bytes": a,
                "level": worst, "home_level": home_level(t, a), "target_avail_bytes": home_target(t),
                "low_avail_bytes": plan::home_low(t),
                "filesystems": fss, "version": env!("CARGO_PKG_VERSION"),
                "needs_supervision": read_marker(),
            })
        );
        return;
    }
    if hook {
        for f in fss.iter().filter(|f| f.level != Level::Ok) {
            let pct = if f.total_bytes > 0 {
                f.avail_bytes * 100 / f.total_bytes
            } else {
                0
            };
            println!(
                "DISK {}: only {} free ({pct}%) on {} ({}). Before writing large outputs, run `diskreap scan` and \
                 follow the disk-cleanup skill. Do not use plain `du`/`find` over $HOME (network mounts hang).",
                if f.level == Level::Critical { "CRITICAL" } else { "LOW" },
                human(f.avail_bytes),
                util::hostname(),
                f.path
            );
        }
        if fss.iter().any(|f| f.level != Level::Ok) {
            if let Some(l) = growth::hook_line(&home()) {
                println!("{l}");
            }
        }
        return;
    }
    for f in &fss {
        let pct = if f.total_bytes > 0 {
            f.avail_bytes * 100 / f.total_bytes
        } else {
            0
        };
        println!(
            "{}: {} — {} free of {} ({pct}%), level {:?}",
            util::hostname(),
            f.path,
            human(f.avail_bytes),
            human(f.total_bytes),
            f.level
        );
    }
    println!(
        "auto for $HOME: acts below {} free, then restores {}",
        human(plan::home_low(t)),
        human(home_target(t))
    );
    if let Some(p) = Plan::load() {
        println!(
            "last plan: {} scan {} ago, {} reclaimable",
            p.mode,
            ago(p.created),
            human(p.reclaimable())
        );
        if !p.review.is_empty() {
            let total: u64 = p.review.iter().map(|r| r.bytes).sum();
            println!(
                "worktrees needing a human (report only): {} holding {} — `diskreap scan` lists them",
                p.review.len(),
                human(total)
            );
        }
    }
}

fn auto(dry_run: bool, force: bool, min_level: Level) {
    let _lock = lock_or_exit("auto.lock");
    let (t, a) = fs_space(&home()).unwrap_or((0, 0));
    let home_lvl = home_level(t, a);
    let worst = plan::watched_filesystems()
        .iter()
        .map(|f| f.level)
        .max()
        .unwrap_or(home_lvl);
    println!(
        "[{}] {}: {} free in $HOME ({:?}); worst watched filesystem {:?}",
        now(),
        util::hostname(),
        human(a),
        home_lvl,
        worst
    );
    if !dry_run && home_lvl != Level::Critical {
        clear_marker();
    }
    // Growth history for `diskreap growth` and the session hook: every run while $HOME is
    // under pressure, every few hours otherwise (one hang-proof walk, ~30 s per 200 GB).
    if !dry_run && growth::due(&home(), home_lvl != Level::Ok) {
        growth::save(&growth::take(&home()));
    }
    // Below the operator floor (min_free_gib) `auto` acts at `low` even under
    // `--min-level critical`: that is the point of setting a floor above the built-in thresholds.
    let floor_breached = util::min_free_bytes().is_some_and(|f| a < f.min(t / 2));
    if worst < min_level && !force && !floor_breached {
        return;
    }
    // Only a temp filesystem is under pressure: clean temp entries (judged by
    // that filesystem's level), not $HOME by $HOME's healthy policy.
    let tmp_only = home_lvl < min_level && !force && !floor_breached;
    let cats: Vec<String> = if tmp_only {
        vec!["tmp".into()]
    } else {
        Vec::new()
    };
    let target = home_target(t);
    for full in [false, true] {
        // Keep-above makes `auto` act on every hourly run while a disk stays low; a
        // big disk that safe cleanup cannot bring back would otherwise get a full walk every
        // hour. Escalate to the full scan at most every FULL_AUTO_EVERY, unless critical.
        if full && home_lvl != Level::Critical && !dry_run && !force && full_auto_recent() {
            println!("full scan skipped: the last one ran under {}h ago", FULL_AUTO_EVERY_SECS / 3600);
            break;
        }
        if full && !dry_run {
            stamp_full_auto();
        }
        let plan = plan::scan(&ScanOpts {
            full,
            level: home_lvl,
            root: None,
            threads: THREADS,
            review: false,
        });
        plan.save();
        println!(
            "{} scan: {:.0}s, {} reclaimable",
            plan.mode,
            plan.scan_secs,
            human(plan.reclaimable())
        );
        let r = act::apply(
            &plan,
            &act::ApplyOpts {
                apply: !dry_run,
                categories: &cats,
                until_avail: if tmp_only { None } else { Some(target) },
                quiet: false,
            },
        );
        let freed = if dry_run {
            r.est_bytes
        } else {
            r.freed_df_bytes
        };
        println!(
            "{} {}",
            if dry_run { "would free ~" } else { "freed" },
            human(freed)
        );
        let now_avail = fs_space(&home()).map(|s| s.1).unwrap_or(0);
        if dry_run || tmp_only || now_avail >= target {
            return;
        }
    }
    let now_avail = fs_space(&home()).map(|s| s.1).unwrap_or(0);
    let lvl = home_level(t, now_avail);
    if lvl != Level::Ok {
        println!(
            "still {lvl:?} after safe cleanup: a human/agent must review `diskreap scan --full -v` (report-only items)"
        );
    }
    if lvl == Level::Critical {
        write_marker(lvl, t, now_avail);
        std::process::exit(3);
    }
    clear_marker();
}

const FULL_AUTO_EVERY_SECS: i64 = 6 * 3600;

fn full_auto_stamp() -> PathBuf {
    util::state_dir().join("auto-full.stamp")
}

fn full_auto_recent() -> bool {
    std::fs::read_to_string(full_auto_stamp())
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .is_some_and(|at| now() - at < FULL_AUTO_EVERY_SECS)
}

fn stamp_full_auto() {
    let _ = std::fs::write(full_auto_stamp(), now().to_string());
}

/// `needs-supervision.json`: $HOME is still critical after everything safe was done.
/// An orchestrator (`status --json` → `needs_supervision`) starts a supervised run for
/// the host; `since` keeps the first time it was seen, so the age of the problem shows.
fn marker_path() -> PathBuf {
    util::state_dir().join("needs-supervision.json")
}

fn read_marker() -> serde_json::Value {
    std::fs::read(marker_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(serde_json::Value::Null)
}

fn write_marker(level: Level, total: u64, avail: u64) {
    let t = now();
    let since = read_marker().get("since").and_then(|v| v.as_i64()).unwrap_or(t);
    let m = serde_json::json!({
        "host": util::hostname(), "since": since, "updated": t, "level": level,
        "avail_bytes": avail, "total_bytes": total, "version": env!("CARGO_PKG_VERSION"),
    });
    let tmp = marker_path().with_extension("json.tmp");
    if std::fs::write(&tmp, m.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, marker_path());
    }
}

fn clear_marker() {
    let _ = std::fs::remove_file(marker_path());
}

fn print_plan(p: &Plan, verbose: bool) {
    let pct = if p.total > 0 {
        p.avail * 100 / p.total
    } else {
        0
    };
    println!(
        "{} — {} free of {} ({pct}%), level {:?}; {} scan in {:.1}s",
        p.host,
        human(p.avail),
        human(p.total),
        p.level,
        p.mode,
        p.scan_secs
    );
    let mut cats: Vec<&str> = p.items.iter().map(|i| i.cat.as_str()).collect();
    cats.dedup();
    let mut seen = std::collections::HashSet::new();
    for cat in [
        "docker",
        "log",
        "tmp",
        "agent-spool",
        "build-output",
        "cache",
        "offloaded",
        "worktree",
        "backup",
        "dedupe",
        "report",
    ] {
        if !cats.contains(&cat) || !seen.insert(cat) {
            continue;
        }
        let ok: Vec<_> = p.items.iter().filter(|i| i.cat == cat && i.ok).collect();
        let no: Vec<_> = p.items.iter().filter(|i| i.cat == cat && !i.ok).collect();
        let sum: u64 = ok.iter().map(|i| i.bytes).sum();
        if cat == "report" {
            println!("\nREPORT ONLY (a human decides):");
        } else {
            println!(
                "\n{cat}: {} reclaimable in {} item(s), {} skipped",
                human(sum),
                ok.len(),
                no.len()
            );
        }
        for i in ok.iter().take(if verbose { usize::MAX } else { 12 }) {
            println!("  {:>8}  {}  {}", human(i.bytes), i.path, i.why);
        }
        if ok.len() > 12 && !verbose {
            println!("  … {} more (-v)", ok.len() - 12);
        }
        let show_skips = verbose || cat == "report" || cat == "worktree";
        for i in no
            .iter()
            .filter(|_| show_skips)
            .filter(|i| !p.review.iter().any(|r| r.path == i.path)) // listed below, with owners
            .take(if verbose { usize::MAX } else { 15 })
        {
            println!("  {:>8}  {}  — {}", human(i.bytes), i.path, i.why);
        }
    }
    print_review(p, verbose);
    if !p.top.is_empty() {
        println!("\nLARGEST DIRECTORIES:");
        for (path, b, n) in p.top.iter().take(15) {
            println!("  {:>8}  {path}  (modified {} ago)", human(*b), ago(*n));
        }
    }
    if !p.stalled.is_empty() {
        println!(
            "\nSTALLED (abandoned after 15s — dead mount or failing disk?): {}",
            p.stalled.join(", ")
        );
    }
    if !p.skipped_mounts.is_empty() {
        println!(
            "\nskipped {} other mount(s) under $HOME",
            p.skipped_mounts.len()
        );
    }
    if !p.kept.is_empty() {
        println!("protected by .diskreap-keep: {}", p.kept.join(", "));
    }
    println!(
        "\nTOTAL reclaimable now: {}{}. Next: `diskreap clean` (dry run) → `diskreap clean --apply`",
        human(p.reclaimable()),
        if p.mode == "quick" { " (quick scan; `--full` finds deeper items)" } else { "" }
    );
}

/// Dirty and unmerged worktrees: never deleted by diskreap, so say so loudly instead of
/// letting "0 B reclaimable" read as "nothing here".
fn print_review(p: &Plan, verbose: bool) {
    if p.review.is_empty() {
        return;
    }
    let total: u64 = p.review.iter().map(|r| r.bytes).sum();
    let unmerged = p.review.iter().filter(|r| r.kind == "unmerged").count();
    println!(
        "\nWORKTREES NEEDING A HUMAN (report only, never deleted): {} holding {} ({} dirty, {unmerged} unmerged)",
        p.review.len(),
        human(total),
        p.review.len() - unmerged
    );
    for r in p.review.iter().take(if verbose { usize::MAX } else { 15 }) {
        println!(
            "  {:>8}  {:<8}  {:>4} ago  {}  [{}]  owner: {}  {}",
            human(r.bytes),
            r.kind,
            ago(r.newest),
            r.branch,
            r.state,
            r.owner,
            r.path
        );
    }
    if p.review.len() > 15 && !verbose {
        println!("  … {} more (-v)", p.review.len() - 15);
    }
}

fn du(p: PathBuf, depth: usize, top: usize) {
    let mounts = mounts::list();
    let t = std::time::Instant::now();
    let w = walk::walk(
        walk::Opts {
            skip: mounts::below(&mounts, &p),
            root: p.clone(),
            size_all: true,
            report_depth: depth,
            max_depth: None,
            stall: std::time::Duration::from_secs(15),
            threads: THREADS,
        },
        Box::new(rules::Rules { quick: false }),
    );
    let mut nodes: Vec<_> = w.nodes.into_iter().filter(|n| n.1 >= 1).collect();
    nodes.sort_by(|a, b| b.2.cmp(&a.2));
    println!(
        "{:>8}  {}  ({:.1}s)",
        human(w.total),
        p.display(),
        t.elapsed().as_secs_f64()
    );
    for (path, _, b, n) in nodes.iter().take(top) {
        println!(
            "{:>8}  {}  (modified {} ago)",
            human(*b),
            path.display(),
            ago(*n)
        );
    }
    for s in &w.stalled {
        println!("STALLED: {}", s.display());
    }
    if !w.skipped_mounts.is_empty() || w.errors > 0 {
        println!(
            "(skipped {} mount(s), {} unreadable)",
            w.skipped_mounts.len(),
            w.errors
        );
    }
}
