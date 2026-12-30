//! The probe runner and the local wake trust file.
//!
//! A probe is a shell command written into a **shared** database by any machine, so it runs
//! on this machine only after `cort wake trust` recorded its SHA-256 in `wake-trust.json`
//! under the memory data directory. The runner starts each probe in its own process group
//! (`sh -c`, the project root as cwd, null stdin, captured stdout, discarded stderr) and
//! kills the whole group when the probe ends -- on its deadline (clamped by the run's
//! remaining total) or on its own normal exit. A child that leaves the group on its own
//! (setsid/daemonize) is outside cort's reach and may hold the pipe open; the bytes already
//! read are kept and the run still ends within its budget.

use serde::Serialize;
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// stdout is matched against `--expect` from its first 16 KiB; the rest is drained, never
/// kept (a writer bigger than the pipe would block forever if the read stopped).
pub const STDOUT_CAP: usize = 16 * 1024;
/// The design's probe budgets: 2 s each, 5 s in total per wake.
pub const PER_PROBE: Duration = Duration::from_secs(2);
pub const TOTAL: Duration = Duration::from_secs(5);
/// How often the runner looks at a running probe.
const POLL: Duration = Duration::from_millis(2);
/// The floor on reading a finished probe's remaining stdout: a probe that exits just
/// before its deadline must not lose its output to a read window shorter than the reader
/// needs. The overshoot past the deadline is bounded by this.
const READ_GRACE: Duration = Duration::from_millis(100);
/// How long to wait for the SIGKILLed leader to become reapable. A leader stuck in D state
/// is reported as `timeout` and left for this process's exit to reap: the run never blocks
/// past its budget plus this.
const KILL_WAIT: Duration = Duration::from_millis(500);

/// One probe to run: the check's name, the command, and the optional `--expect` regex.
pub struct ProbeSpec {
    pub name: String,
    pub cmd: String,
    pub expect: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProbeOutcome {
    /// Exit 0 and, when given, `--expect` matched stdout.
    Ok,
    /// Anything else that ran to completion, with its exit code.
    Missing,
    /// The per-probe budget ran out; the process group was killed.
    Timeout,
    /// Not run: this machine never trusted the command's hash.
    Untrusted,
    /// Not run: the total budget was already spent.
    Skipped,
    /// The probe could not even be started (no shell): a cort-side failure, never the
    /// checked thing being absent.
    Error,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProbeResult {
    pub name: String,
    pub outcome: ProbeOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub sha8: String,
    /// Only on `error`: why the probe could not be started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The local trust list: SHA-256 hex digests of probe command bytes this machine runs.
#[derive(Debug)]
pub struct Trust {
    commands: BTreeSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TrustError {
    /// The file exists but is not a JSON list of SHA-256 hex strings. The caller treats it
    /// as empty and reports this message; it never panics.
    Invalid(String),
}

impl Trust {
    pub fn empty() -> Self {
        Trust {
            commands: BTreeSet::new(),
        }
    }

    pub fn from_commands(commands: BTreeSet<String>) -> Self {
        Trust { commands }
    }

    /// The trusted hashes themselves (for merging before a rewrite).
    pub fn into_commands(self) -> BTreeSet<String> {
        self.commands
    }

    pub fn len(&self) -> usize {
        self.commands.len()
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    pub fn is_trusted(&self, cmd: &str) -> bool {
        self.commands.contains(&Trust::hash(cmd))
    }

    pub fn path(dir: &Path) -> PathBuf {
        dir.join("wake-trust.json")
    }

    /// SHA-256 of the command's bytes, lowercase hex: the same command hashes alike on
    /// every machine, so one trust entry covers the fleet's identical probes.
    pub fn hash(cmd: &str) -> String {
        crate::memory::hash(cmd.as_bytes())
    }

    pub fn sha8(cmd: &str) -> String {
        Trust::hash(cmd).chars().take(8).collect()
    }

    /// Missing file: empty. Unreadable or malformed file: [`TrustError::Invalid`].
    pub fn load(dir: &Path) -> Result<Trust, TrustError> {
        let body = match std::fs::read_to_string(Trust::path(dir)) {
            Ok(body) => body,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Trust::empty()),
            Err(e) => {
                return Err(TrustError::Invalid(format!(
                    "wake-trust.json cannot be read: {e}"
                )))
            }
        };
        let invalid = || {
            TrustError::Invalid(
                "wake-trust.json is not a JSON list of SHA-256 hex strings".to_string(),
            )
        };
        let list: Vec<String> = serde_json::from_str(&body).map_err(|_| invalid())?;
        let hex = |entry: &str| {
            entry.len() == 64
                && entry
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let commands = list.into_iter().collect::<BTreeSet<_>>();
        (commands.iter().all(|entry| hex(entry)))
            .then_some(Trust { commands })
            .ok_or_else(invalid)
    }

    /// Write the trust list atomically (temp file plus rename, the data-dir helper).
    pub fn write(dir: &Path, commands: &BTreeSet<String>) -> Result<(), String> {
        let list: Vec<&String> = commands.iter().collect();
        let body = serde_json::to_string(&list).map_err(|e| e.to_string())?;
        crate::data_dir::write_atomic(&Trust::path(dir), &body).map_err(|e| e.to_string())
    }
}

#[cfg(unix)]
use std::os::raw::c_int;

#[cfg(unix)]
extern "C" {
    /// Kill every process in a group. Same minimal-FFI style as `detach.rs`'s `setsid`: one
    /// function, no libc crate.
    fn kill(pid: c_int, sig: c_int) -> c_int;
}

/// SIGKILL (9) the probe's whole process group: the `sh`, and any background child it
/// forked, which a kill of the leader alone would leave running.
///
/// Known window, accepted deliberately: on the normal-exit path the leader has already been
/// reaped when this is called, so in principle its pid -- and with it `-pid` as a group id --
/// could have been reused in the microseconds between `try_wait` returning and the kill.
/// Closing it needs `waitid(WEXITED|WNOWAIT)`-style reap-later detection through an FFI
/// whose `siginfo_t` layout is platform-specific, which is riskier than the window itself
/// (pid reuse needs a full pid-space wrap plus a new process group at exactly that id, both
/// within microseconds). A child that leaves the group on its own (setsid/daemonize) is
/// outside this reach entirely.
#[cfg(unix)]
pub(crate) fn kill_group(leader: u32) {
    // SAFETY: kill(2) is an async-signal-safe syscall whose arguments are plain integers;
    // the return is deliberately ignored (ESRCH means the group is already gone).
    unsafe { kill(-(leader as c_int), 9) };
}

#[cfg(not(unix))]
pub(crate) fn kill_group(leader: u32) {
    // Without process groups only the leader can be signalled; a non-unix build still
    // reaps it below and never leaves a zombie of its own.
    let _ = leader;
}

/// Leader PID of the currently running probe's process group (0 when none).
static ACTIVE_PROBE_PGID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Kill whichever probe process group is currently running, if any. Called by the `hook-wake`
/// watchdog before exiting the process so no probe child outlives the hook.
pub fn kill_active_probe_group() {
    let pid = ACTIVE_PROBE_PGID.load(std::sync::atomic::Ordering::Acquire);
    if pid != 0 {
        kill_group(pid);
    }
}

struct ActiveGroupGuard(u32);

impl Drop for ActiveGroupGuard {
    fn drop(&mut self) {
        let _ = ACTIVE_PROBE_PGID.compare_exchange(
            self.0,
            0,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        );
    }
}

/// How one probe ended.
enum Ended {
    Exited(std::process::ExitStatus),
    TimedOut,
    /// `try_wait`/`wait` itself failed: the probe ran, but its status is unknown.
    Unknown,
}

/// Run the probes sequentially in name order. Trust and the total budget are checked
/// before each probe is started, so neither ever spawns a process. A probe's own budget
/// is clamped by what is left of the run's total: one started at 4.9 s of a 5 s total dies
/// at 5.0 s, not at its own deadline.
pub fn run_probes(
    root: &Path,
    probes: &[ProbeSpec],
    trust: &Trust,
    per_probe: Duration,
    total: Duration,
) -> Vec<ProbeResult> {
    run_probes_with_shell(root, probes, trust, per_probe, total, "sh")
}

/// Test seam: the shell itself is injectable so a spawn failure (a missing shell) can be
/// exercised. Nothing outside the tests passes anything but `sh`.
#[doc(hidden)]
pub fn run_probes_with_shell(
    root: &Path,
    probes: &[ProbeSpec],
    trust: &Trust,
    per_probe: Duration,
    total: Duration,
    shell: &str,
) -> Vec<ProbeResult> {
    let mut ordered: Vec<&ProbeSpec> = probes.iter().collect();
    ordered.sort_by(|a, b| a.name.cmp(&b.name));
    let started = Instant::now();
    let mut out = Vec::with_capacity(ordered.len());
    for spec in ordered {
        if !trust.is_trusted(&spec.cmd) {
            out.push(ProbeResult {
                name: spec.name.clone(),
                outcome: ProbeOutcome::Untrusted,
                exit_code: None,
                sha8: Trust::sha8(&spec.cmd),
                reason: None,
            });
            continue;
        }
        let remaining = total.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            out.push(ProbeResult {
                name: spec.name.clone(),
                outcome: ProbeOutcome::Skipped,
                exit_code: None,
                sha8: Trust::sha8(&spec.cmd),
                reason: None,
            });
            continue;
        }
        out.push(run_one(root, spec, per_probe.min(remaining), shell));
    }
    out
}

fn run_one(root: &Path, spec: &ProbeSpec, per_probe: Duration, shell: &str) -> ProbeResult {
    let sha8 = Trust::sha8(&spec.cmd);
    let mut command = Command::new(shell);
    command
        .arg("-c")
        .arg(&spec.cmd)
        // Relative paths in a probe mean the project root (--root), the same root on
        // every machine that runs the check.
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // The probe gets its own process group, so a timeout can kill the whole tree --
        // including a background child the probe forked -- with one signal.
        command.process_group(0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            // Cort could not start the probe: that is cort's failure, not evidence the
            // checked thing is missing.
            return ProbeResult {
                name: spec.name.clone(),
                outcome: ProbeOutcome::Error,
                exit_code: None,
                sha8,
                reason: Some(format!("cannot spawn {shell}: {error}")),
            };
        }
    };
    let pid = child.id();
    ACTIVE_PROBE_PGID.store(pid, std::sync::atomic::Ordering::Release);
    let _active_group = ActiveGroupGuard(pid);
    // A reader thread drains stdout, appending into shared storage (capped at
    // STDOUT_CAP) as the bytes arrive, and signals once it reaches the pipe's end. A
    // holder that outlives every grace (a setsid'd daemon keeping the write end open)
    // cannot take back what already arrived: the runner grades on the shared buffer.
    let pipe = child.stdout.take();
    let kept = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let shared = std::sync::Arc::clone(&kept);
    let (sent, got) = std::sync::mpsc::channel::<()>();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        if let Some(mut pipe) = pipe {
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut out) = shared.lock() {
                            if out.len() < STDOUT_CAP {
                                let room = STDOUT_CAP - out.len();
                                out.extend_from_slice(&buf[..n.min(room)]);
                            }
                        }
                    }
                }
            }
        }
        let _ = sent.send(());
    });
    let deadline = Instant::now() + per_probe;
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // The leader is done, whatever it left behind is not: a background child
                // it forked keeps the group (and the pipe's write end) alive. Kill the
                // group here too -- ESRCH when nothing is left is fine -- so no process
                // the probe started outlives it and the reader gets its EOF at once.
                kill_group(child.id());
                break Ended::Exited(status);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_group(child.id());
                    // Bounded reap: a SIGKILLed leader dies at once unless it is stuck in
                    // D state, and the run never blocks past its budget plus KILL_WAIT.
                    // A leader still unreaped at the bound is reported as timed out and
                    // left for this process's exit to collect.
                    let kill_deadline = Instant::now() + KILL_WAIT;
                    while Instant::now() < kill_deadline
                        && !child.try_wait().is_ok_and(|status| status.is_some())
                    {
                        std::thread::sleep(POLL);
                    }
                    break Ended::TimedOut;
                }
                std::thread::sleep(POLL);
            }
            Err(_) => {
                // The status is unreadable; the process may still be running. Kill the
                // group rather than leave it: no process outlives a probe.
                kill_group(child.id());
                break Ended::Unknown;
            }
        }
    };
    // Once the leader exits, allow only the grace for the reader to reach EOF, while
    // retaining whatever bytes arrived even if an escaped child keeps the pipe open.
    let _ = got.recv_timeout(
        READ_GRACE.min((deadline + KILL_WAIT).saturating_duration_since(Instant::now())),
    );
    let stdout = kept.lock().map(|buf| buf.clone()).unwrap_or_default();
    // A child outside the group can keep the pipe open; do not wait for the reader.
    drop(reader);
    match ended {
        Ended::TimedOut => ProbeResult {
            name: spec.name.clone(),
            outcome: ProbeOutcome::Timeout,
            exit_code: None,
            sha8,
            reason: None,
        },
        Ended::Unknown => ProbeResult {
            name: spec.name.clone(),
            outcome: ProbeOutcome::Missing,
            exit_code: None,
            sha8,
            reason: None,
        },
        Ended::Exited(status) => {
            let code = status.code();
            let matched = match &spec.expect {
                None => true,
                Some(pattern) => match regex::Regex::new(pattern) {
                    Ok(re) => re.is_match(&String::from_utf8_lossy(&stdout)),
                    // A pattern that cannot compile (only possible in a hand-written row:
                    // add validates) can never match, so the check reads missing.
                    Err(_) => false,
                },
            };
            if status.success() && matched {
                ProbeResult {
                    name: spec.name.clone(),
                    outcome: ProbeOutcome::Ok,
                    exit_code: code,
                    sha8,
                    reason: None,
                }
            } else {
                ProbeResult {
                    name: spec.name.clone(),
                    outcome: ProbeOutcome::Missing,
                    exit_code: code,
                    sha8,
                    reason: None,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kill_active_probe_group_stops_running_probe() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = "sleep 30";
        let trust = Trust::from_commands([Trust::hash(cmd)].into_iter().collect());
        let root = dir.path().to_path_buf();
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            let spec = ProbeSpec {
                name: "slow".into(),
                cmd: cmd.into(),
                expect: None,
            };
            run_probes(
                &root,
                &[spec],
                &trust,
                Duration::from_secs(30),
                Duration::from_secs(30),
            )
        });
        let wait_until = Instant::now() + Duration::from_secs(2);
        while ACTIVE_PROBE_PGID.load(std::sync::atomic::Ordering::Acquire) == 0
            && Instant::now() < wait_until
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_ne!(
            ACTIVE_PROBE_PGID.load(std::sync::atomic::Ordering::Acquire),
            0,
            "probe should have registered its active process group"
        );
        kill_active_probe_group();
        let results = handle.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(results.len(), 1);
        assert_eq!(
            ACTIVE_PROBE_PGID.load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }
}
