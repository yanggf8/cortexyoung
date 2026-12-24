//! Where a prompt hook was when it stalled.
//!
//! A hook the harness kills at its limit writes no usage row, so on 2026-12-20 a `hook-remind`
//! killed after 5.5 s on NUC11i5 left nothing that said what it had been waiting for. Each run
//! now appends its phases to a small file of its own and removes it at the end; a file that
//! outlives its run is recorded by a later run as one `unfinished` row. The file sits in the
//! memory-backed runtime directory where there is one, because the stall to be explained is
//! usually the disk's: a trace (or a watchdog's usage row) on that disk would stall with it.
//!
//! Everything here is best effort: a trace that cannot be written costs the trace, not the hook.

use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A finished run at least this long says where the time went.
pub const SLOW_RUN: Duration = Duration::from_millis(1_000);
/// A trace this old belongs to a dead run: far past the 5 s the harness allows.
pub const ABANDONED_AFTER: Duration = Duration::from_secs(30);
/// Traces recorded per run, so a pile of them cannot slow a prompt.
const HARVEST_MAX: usize = 20;

struct Trace {
    /// `None` when the file could not be created: phases are still timed for a slow row.
    file: Option<(fs::File, PathBuf)>,
    started: Instant,
    before_main_ms: Option<u64>,
    io_full_avg10: Option<f64>,
    phases: Vec<(&'static str, u64)>,
}

static TRACE: Mutex<Option<Trace>> = Mutex::new(None);

/// `CORT_MEMORY_DIR` first, so a redirected run never touches the real one; then the runtime
/// directory (tmpfs on systemd Linux); then the data directory (macOS has no runtime directory).
pub fn dir() -> PathBuf {
    let set = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    let base = match (set("CORT_MEMORY_DIR"), set("XDG_RUNTIME_DIR")) {
        (None, Some(runtime)) => PathBuf::from(runtime).join("cortexyoung"),
        _ => crate::data_dir::data_dir(),
    };
    base.join("hook-inflight")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Start this process's trace. Call once, before anything that can stall.
pub fn begin(harness: &str, started: Instant) {
    let before_main_ms =
        since_exec_ms().map(|ms| ms.saturating_sub(started.elapsed().as_millis() as u64));
    let io_full_avg10 = fs::read_to_string("/proc/pressure/io")
        .ok()
        .and_then(|text| full_avg10(&text));
    let header = json!({
        "harness": harness,
        "before_main_ms": before_main_ms,
        "io_full_avg10": io_full_avg10,
    });
    let trace = Trace {
        file: create(&dir(), &header),
        started,
        before_main_ms,
        io_full_avg10,
        phases: Vec::new(),
    };
    if let Ok(mut slot) = TRACE.lock() {
        *slot = Some(trace);
    }
}

fn create(dir: &Path, header: &Value) -> Option<(fs::File, PathBuf)> {
    crate::seed_store::private_dir(dir).ok()?;
    let path = dir.join(format!("{}-{}.trace", now_ms(), std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).ok()?;
    file.write_all(format!("{header}\n").as_bytes()).ok()?;
    Some((file, path))
}

/// The run is entering `name`. Does nothing in a process that never called [`begin`].
pub fn phase(name: &'static str) {
    let Ok(mut slot) = TRACE.lock() else { return };
    let Some(trace) = slot.as_mut() else { return };
    let at = trace.started.elapsed().as_millis() as u64;
    trace.phases.push((name, at));
    if let Some((file, _)) = trace.file.as_mut() {
        let _ = file.write_all(format!("{name}\t{at}\n").as_bytes());
    }
}

/// Add what a slow run spent its time on to its own usage row; a quick run adds nothing.
pub fn annotate_slow(row: &mut Value) {
    let Ok(slot) = TRACE.lock() else { return };
    let Some(trace) = slot.as_ref() else { return };
    let elapsed = trace.started.elapsed().as_millis() as u64;
    let before_main = trace.before_main_ms.unwrap_or(0);
    if u128::from(elapsed + before_main) < SLOW_RUN.as_millis() {
        return;
    }
    row["elapsed_ms"] = json!(elapsed);
    row["before_main_ms"] = json!(trace.before_main_ms);
    row["io_full_avg10"] = json!(trace.io_full_avg10);
    if let Some((name, ms)) = slowest(&trace.phases, elapsed) {
        row["slow_phase"] = json!(name);
        row["slow_phase_ms"] = json!(ms);
    }
}

fn slowest(phases: &[(&'static str, u64)], end: u64) -> Option<(&'static str, u64)> {
    phases
        .iter()
        .enumerate()
        .map(|(i, (name, at))| {
            let next = phases.get(i + 1).map_or(end, |(_, next)| *next);
            (*name, next.saturating_sub(*at))
        })
        .max_by_key(|(_, ms)| *ms)
}

/// How long this run has taken so far, counted from the process's creation when that is known
/// (the shim and loading the binary included), else from `started`.
pub fn spent(started: Instant) -> Duration {
    let before_main = TRACE
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().and_then(|trace| trace.before_main_ms))
        .unwrap_or(0);
    started.elapsed() + Duration::from_millis(before_main)
}

/// The run is over: nothing is left to explain.
pub fn finish() {
    let trace = TRACE.lock().ok().and_then(|mut slot| slot.take());
    if let Some((_, path)) = trace.and_then(|trace| trace.file) {
        let _ = fs::remove_file(path);
    }
}

/// One run that never finished.
#[derive(Debug, PartialEq)]
pub struct Unfinished {
    /// Wall clock at its start, which is when its usage row belongs.
    pub started_ms: i64,
    pub harness: String,
    /// The last phase it entered, and when (ms after `main` began).
    pub phase: String,
    pub phase_at_ms: u64,
    pub before_main_ms: Option<u64>,
    pub io_full_avg10: Option<f64>,
}

/// Take the traces of dead runs out of `dir`, oldest first. Removing the file is the claim, so
/// two prompts at once record a run only once.
pub fn harvest(dir: &Path) -> Vec<Unfinished> {
    harvest_at(dir, now_ms())
}

fn harvest_at(dir: &Path, now_ms: u64) -> Vec<Unfinished> {
    let symlink = fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink());
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    if symlink {
        return Vec::new();
    }
    let mut dead: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|entry| {
            let name = entry.file_name();
            let (started, _) = name.to_str()?.strip_suffix(".trace")?.split_once('-')?;
            let started = started.parse::<u64>().ok()?;
            let age = u128::from(now_ms.saturating_sub(started));
            (age >= ABANDONED_AFTER.as_millis()).then(|| (started, entry.path()))
        })
        .collect();
    dead.sort();
    dead.truncate(HARVEST_MAX);
    dead.into_iter()
        .filter_map(|(started, path)| {
            let text = fs::read_to_string(&path).unwrap_or_default();
            fs::remove_file(&path).ok()?;
            Some(parse(started, &text))
        })
        .collect()
}

/// A run killed before its first complete line still counts, as phase `unknown`.
fn parse(started: u64, text: &str) -> Unfinished {
    let mut lines = text
        .split_inclusive('\n')
        .filter_map(|l| l.strip_suffix('\n'));
    let header: Value = lines
        .next()
        .and_then(|line| serde_json::from_str(line).ok())
        .unwrap_or(Value::Null);
    let last = lines
        .filter_map(|line| line.split_once('\t'))
        .filter_map(|(name, at)| Some((name, at.parse::<u64>().ok()?)))
        .next_back();
    let (phase, phase_at_ms) = last.unwrap_or(("unknown", 0));
    Unfinished {
        started_ms: i64::try_from(started).unwrap_or(i64::MAX),
        harness: header["harness"].as_str().unwrap_or("unknown").to_string(),
        phase: phase.to_string(),
        phase_at_ms,
        before_main_ms: header["before_main_ms"].as_u64(),
        io_full_avg10: header["io_full_avg10"].as_f64(),
    }
}

/// The share of the last 10 s in which every task was stalled on I/O, from `/proc/pressure/io`.
fn full_avg10(text: &str) -> Option<f64> {
    text.lines()
        .find_map(|line| line.strip_prefix("full avg10="))?
        .split(' ')
        .next()?
        .parse()
        .ok()
}

/// Milliseconds since this process was created. The installed shim `exec`s the binary under the
/// same pid, so this covers the shim and loading the binary from disk. Linux only.
#[cfg(target_os = "linux")]
fn since_exec_ms() -> Option<u64> {
    extern "C" {
        fn sysconf(name: i32) -> std::os::raw::c_long;
    }
    const SC_CLK_TCK: i32 = 2;
    // SAFETY: `sysconf` only reads a constant of the running system.
    let hz = u64::try_from(unsafe { sysconf(SC_CLK_TCK) })
        .ok()
        .filter(|hz| *hz > 0)?;
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    let start_ms = start_ticks(&stat)? * 1_000 / hz;
    let uptime = fs::read_to_string("/proc/uptime").ok()?;
    let uptime: f64 = uptime.split(' ').next()?.parse().ok()?;
    Some(((uptime * 1_000.0) as u64).saturating_sub(start_ms))
}

#[cfg(not(target_os = "linux"))]
fn since_exec_ms() -> Option<u64> {
    None
}

/// Field 22 of `/proc/<pid>/stat`, counted after the command name, which may hold spaces.
#[cfg(target_os = "linux")]
fn start_ticks(stat: &str) -> Option<u64> {
    stat.rsplit_once(") ")?.1.split(' ').nth(19)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_slowest_phase_counts_the_one_still_running() {
        assert_eq!(slowest(&[], 10), None);
        assert_eq!(
            slowest(&[("stdin", 0), ("git", 5), ("nudge", 30)], 40),
            Some(("git", 25))
        );
        assert_eq!(
            slowest(&[("stdin", 0), ("nudge", 30)], 4_000),
            Some(("nudge", 3_970))
        );
    }

    #[test]
    fn a_torn_trace_reads_up_to_its_last_whole_line() {
        let run = parse(
            7,
            "{\"harness\":\"codex\",\"io_full_avg10\":42.5}\ngit\t3\nnudge\t9\naf",
        );
        assert_eq!((run.phase.as_str(), run.phase_at_ms), ("nudge", 9));
        assert_eq!(run.harness, "codex");
        assert_eq!(run.io_full_avg10, Some(42.5));
        let empty = parse(7, "{\"harn");
        assert_eq!(
            (empty.phase.as_str(), empty.harness.as_str()),
            ("unknown", "unknown")
        );
    }

    #[test]
    fn harvest_takes_only_dead_runs_and_each_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("1000-1.trace"), "{}\ngit\t2\n").unwrap();
        fs::write(dir.path().join("40000-2.trace"), "{}\n").unwrap();
        fs::write(dir.path().join("notes.txt"), "x").unwrap();
        let taken = harvest_at(dir.path(), 41_000);
        assert_eq!(taken.len(), 1);
        assert_eq!(
            (taken[0].started_ms, taken[0].phase.as_str()),
            (1_000, "git")
        );
        assert!(harvest_at(dir.path(), 41_000).is_empty());
        assert!(dir.path().join("40000-2.trace").exists());
        assert!(dir.path().join("notes.txt").exists());
    }

    #[test]
    fn pressure_and_start_time_are_read_from_proc_text() {
        let text = "some avg10=1.00 avg60=2.00 avg300=3.00 total=4\nfull avg10=16.19 avg60=43.15 avg300=27.23 total=5\n";
        assert_eq!(full_avg10(text), Some(16.19));
        assert_eq!(full_avg10(""), None);
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                start_ticks("9 (a b) c) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 21"),
                Some(777)
            );
            assert!(since_exec_ms().is_some_and(|ms| ms < 3_600_000));
        }
    }
}
