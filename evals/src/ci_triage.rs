//! `cort-evals ci-triage` — notice a red `ci` run and rerun the transient ones.
//!
//! The contract with `ci.yml`: its result is never altered. This tool can *rerun* a run
//! (`gh run rerun --failed`, GitHub then decides the conclusions again) or *report* it (one
//! AI-Board post); it can never turn red into green, and it never comments on a run.
//!
//! The decision is read from the run's **jobs**, never from the run-level conclusion: a
//! measured run (2026-12-17, this repo) whose macOS jobs were never picked up by a runner has
//! run-level conclusion `failure` while those jobs are `cancelled` with 0 steps and the others
//! `success`. Decision table (`decide` over `read_jobs`):
//!
//! | jobs say                                                | action                            |
//! |---------------------------------------------------------|-----------------------------------|
//! | no job failed, ≥1 cancelled, every cancelled job's check-run annotations say it was not acquired by a runner | Rerun("runner unavailable"), no model asked |
//! | nothing failed, cancelled otherwise (a person, concurrency) | Ignore                          |
//! | some job failed, ilogpipe says RETRYABLE                | Rerun("ilogpipe: RETRYABLE")      |
//! | some job failed, ilogpipe says anything else, or was absent/timed out/unreadable | Report |
//! | any Rerun above on attempt 3 or later                    | Report naming the cause          |
//!
//! Every child process (`gh`, `ilogpipe`, the board client) runs under [`Cmd::timeout`] and its
//! whole process group is killed at that bound. The log handed to ilogpipe is built from the
//! failed-job log alone (ANSI and the `job\tstep\timestamp\t` prefix stripped, failure lines +
//! panic windows + tail kept, capped at [`LOG_CAP`] bytes on a char boundary); nothing from the
//! environment goes into it.
//!
//! The bounds below are chosen against the workflow job's `timeout-minutes: 20`, first cut —
//! none is measured yet (AGENTS.md on time budgets applies when one of them starts to bite).

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const USAGE: &str = "usage: cort-evals ci-triage --run-id ID --repo OWNER/NAME [--dry-run] [--ilogpipe PATH] [--board-client PATH] [--board NAME] [--to NAME[,NAME]]  (triage one completed `ci` run: reads it and its failed log with gh (GH_TOKEN from the environment), decides from the jobs — never the run conclusion — whether to rerun the failed jobs (runner-unavailable cancellations, ilogpipe RETRYABLE, capped at attempt 3) or report to the board, and does only that. --ilogpipe (default: ilogpipe on PATH) gets the stripped, capped failure log on stdin under a 60 s bound and answers one JSON object with verdict OK|RETRYABLE|ATTENTION|BLOCK; anything but RETRYABLE, and every failure mode, is a report. Default --board-client is llm4cc on PATH, --board claude-code, --to cortred. --dry-run prints the decision and the post body and does nothing. Exit 0: carried out, dry run or ignore; 1: a rerun or post was needed and failed; 2: usage)";

// --- bounds ------------------------------------------------------------------------------------

/// `gh run view` (the `--json` read and the `--log-failed` read; the log can be large).
const GH_VIEW_BOUND: Duration = Duration::from_secs(120);
/// One `gh api` check-run annotations read.
const GH_API_BOUND: Duration = Duration::from_secs(30);
/// `gh run rerun --failed`.
const RERUN_BOUND: Duration = Duration::from_secs(60);
/// One board post.
const BOARD_BOUND: Duration = Duration::from_secs(60);
/// The spec's 60 s bound on the model call.
const ILOGPIPE_BOUND: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(5);
const END_GRACE: Duration = Duration::from_millis(500);
/// Stdout cap for `gh` reads: a failed-job log is plain text and megabytes at most.
const GH_OUTPUT_CAP: usize = 8 * 1024 * 1024;
/// ilogpipe stdout cap, the same number as the product's `measure::ILOGPIPE_OUTPUT_CAP`.
const ILOGPIPE_OUTPUT_CAP: usize = 64 * 1024;
const STDERR_CAP: usize = 8 * 1024;

// --- decision constants ------------------------------------------------------------------------

/// A Rerun on this attempt or later becomes a Report naming the cause.
pub const RERUN_ATTEMPT_CAP: u64 = 3;
/// Job conclusions that count as "some job failed". `failure` is the common one; `timed_out`
/// and `startup_failure` are failures GitHub reports per job, not cancellations.
const FAILED_CONCLUSIONS: [&str; 3] = ["failure", "timed_out", "startup_failure"];
const CANCELLED: &str = "cancelled";
/// Annotation wordings that mean "no runner ever picked this job up", matched as
/// case-insensitive substrings of the annotation message. This list is the load-bearing
/// assumption of the runner-unavailable branch: GitHub's exact phrasings, as seen on the
/// measured run, extend it in one place.
const RUNNER_UNAVAILABLE_MARKERS: &[&str] = &[
    "not been acquired by a runner",
    "not acquired by a runner",
    "has not been acquired",
];
const ILOGPIPE_VERDICTS: [&str; 4] = ["OK", "RETRYABLE", "ATTENTION", "BLOCK"];

// --- log trimming constants --------------------------------------------------------------------

/// How much of the trimmed log reaches ilogpipe, at most.
pub const LOG_CAP: usize = 8192;
/// Lines kept after a `panicked` line (the panic context/backtrace).
pub const PANIC_WINDOW: usize = 15;
/// Tail lines always kept, so the run's own summary (`test result: FAILED`) survives even
/// when no hit line matched.
pub const TAIL_LINES: usize = 30;
/// The `gh` log prefix is `job\tstep\ttimestamp\t`; the third field is an ISO-8601 timestamp.
fn looks_like_timestamp(field: &str) -> bool {
    let b = field.as_bytes();
    b.len() >= 19 && b[4] == b'-' && b[7] == b'-' && field.contains('T')
}

/// One line is kept when it contains any of these, case-sensitively: rustc prints `error`,
/// libtest prints `FAILED`, a panic prints `panicked`, workflow commands print `##[error]`.
fn is_failure_line(line: &str) -> bool {
    line.contains("FAILED") || line.contains("panicked") || line.contains("error")
}

// --- run and job views --------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRow {
    pub database_id: i64,
    pub name: String,
    pub conclusion: String,
}

#[derive(Debug, Clone)]
pub struct RunView {
    pub attempt: u64,
    /// Recorded, deliberately never consulted: the measured run had conclusion `failure` while
    /// its macOS jobs were `cancelled` with 0 steps — the jobs are the truth, not this.
    pub conclusion: String,
    pub head_sha: String,
    pub head_branch: String,
    pub url: String,
    pub jobs: Vec<JobRow>,
}

/// What the run's own jobs say, before any model is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobsReading {
    /// Nothing failed, but cancelled jobs exist and every one of them was never acquired by a
    /// runner — the deterministic rerun, no model asked.
    RunnerUnavailable,
    /// Nothing failed; whatever was cancelled was cancelled by a person or concurrency.
    NothingFailed,
    /// At least one job failed; the log (and ilogpipe) decide the rest.
    Failed,
}

/// One ilogpipe answer, parsed.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelAnswer {
    pub verdict: String,
    pub confidence: f64,
    pub reason: String,
}

/// What the model step produced. `Failed` is ilogpipe's own failure (absent, timeout, bad
/// output, non-zero exit); `Skipped` is ours (the failed log could not be read, so there is
/// nothing honest to send). Both decide `Report`.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelInput {
    Answer(ModelAnswer),
    Failed(String),
    Skipped(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Rerun,
    Report,
    Ignore,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Action::Rerun => "rerun",
            Action::Report => "report",
            Action::Ignore => "ignore",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub action: Action,
    /// Why: quoted in the JSON report and, on a Report, in the capped-cause paths.
    pub cause: String,
    /// What the post title quotes — the verdict when ilogpipe gave one, the cause otherwise.
    pub headline: String,
}

#[derive(Debug, Clone)]
pub struct Annotation {
    pub message: String,
}

// --- the pure decision --------------------------------------------------------------------------

fn says_runner_unavailable(message: &str) -> bool {
    let lower = message.to_lowercase();
    RUNNER_UNAVAILABLE_MARKERS.iter().any(|m| lower.contains(m))
}

fn job_annotations_say_runner_unavailable(annotations: &[Annotation]) -> bool {
    // At least one annotation and all of them runner-unavailable: a person or concurrency
    // cancel leaves either no annotation or its own wording, and must not rerun.
    !annotations.is_empty()
        && annotations
            .iter()
            .all(|a| says_runner_unavailable(&a.message))
}

/// Read the jobs into a [`JobsReading`]. Pure: the annotations are passed in, fetched by the
/// caller only when they can matter (nothing failed, something cancelled).
pub fn read_jobs(jobs: &[JobRow], annotations: &HashMap<i64, Vec<Annotation>>) -> JobsReading {
    if jobs
        .iter()
        .any(|j| FAILED_CONCLUSIONS.contains(&j.conclusion.as_str()))
    {
        return JobsReading::Failed;
    }
    let cancelled: Vec<&JobRow> = jobs.iter().filter(|j| j.conclusion == CANCELLED).collect();
    if cancelled.is_empty() {
        return JobsReading::NothingFailed;
    }
    let all_unavailable = cancelled.iter().all(|j| {
        annotations
            .get(&j.database_id)
            .is_some_and(|anns| job_annotations_say_runner_unavailable(anns))
    });
    if all_unavailable {
        JobsReading::RunnerUnavailable
    } else {
        JobsReading::NothingFailed
    }
}

fn rerun_or_report(cause: &str, attempt: u64) -> Decision {
    if attempt >= RERUN_ATTEMPT_CAP {
        let capped = format!("attempt {attempt} reached, not rerunning: {cause}");
        Decision {
            action: Action::Report,
            cause: capped.clone(),
            headline: capped,
        }
    } else {
        Decision {
            action: Action::Rerun,
            cause: cause.to_string(),
            headline: cause.to_string(),
        }
    }
}

/// The decision, a pure function: jobs reading, run attempt, and what the model step produced
/// (`None` only when the reading never asked for a model).
pub fn decide(reading: &JobsReading, attempt: u64, model: Option<&ModelInput>) -> Decision {
    match reading {
        JobsReading::RunnerUnavailable => rerun_or_report("runner unavailable", attempt),
        JobsReading::NothingFailed => Decision {
            action: Action::Ignore,
            cause: String::new(),
            headline: String::new(),
        },
        JobsReading::Failed => match model {
            Some(ModelInput::Answer(answer)) if answer.verdict == "RETRYABLE" => {
                rerun_or_report("ilogpipe: RETRYABLE", attempt)
            }
            Some(ModelInput::Answer(answer)) => Decision {
                action: Action::Report,
                cause: format!("ilogpipe: {}", answer.verdict),
                headline: answer.verdict.clone(),
            },
            Some(ModelInput::Failed(why)) | Some(ModelInput::Skipped(why)) => Decision {
                action: Action::Report,
                cause: why.clone(),
                headline: why.clone(),
            },
            None => Decision {
                action: Action::Report,
                cause: "ilogpipe unavailable".to_string(),
                headline: "ilogpipe unavailable".to_string(),
            },
        },
    }
}

// --- parsing the gh answers ---------------------------------------------------------------------

pub fn parse_run_view(raw: &[u8]) -> Result<RunView, String> {
    let v: Value = serde_json::from_slice(raw)
        .map_err(|e| format!("gh run view --json returned unparseable output: {e}"))?;
    let str_field = |key: &str| v[key].as_str().unwrap_or_default().to_string();
    let jobs = v["jobs"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|j| {
                    Some(JobRow {
                        database_id: j["databaseId"].as_i64()?,
                        name: j["name"].as_str()?.to_string(),
                        conclusion: j["conclusion"].as_str().unwrap_or_default().to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(RunView {
        attempt: v["attempt"].as_u64().unwrap_or(1),
        conclusion: str_field("conclusion"),
        head_sha: str_field("headSha"),
        head_branch: str_field("headBranch"),
        url: str_field("url"),
        jobs,
    })
}

pub fn parse_annotations(raw: &[u8]) -> Result<Vec<Annotation>, String> {
    let v: Value = serde_json::from_slice(raw)
        .map_err(|e| format!("annotations returned unparseable output: {e}"))?;
    let rows = v
        .as_array()
        .ok_or_else(|| "annotations returned no array".to_string())?;
    Ok(rows
        .iter()
        .map(|a| Annotation {
            message: a["message"].as_str().unwrap_or_default().to_string(),
        })
        .collect())
}

/// One parsed ilogpipe answer, or `None` when the output does not carry a verdict this tool
/// knows — that unreadable answer decides `Report`, never a guess.
pub fn parse_model(raw: &[u8]) -> Option<ModelAnswer> {
    let v: Value = serde_json::from_slice(raw).ok()?;
    let verdict = v["verdict"].as_str()?;
    if !ILOGPIPE_VERDICTS.contains(&verdict) {
        return None;
    }
    Some(ModelAnswer {
        verdict: verdict.to_string(),
        confidence: v["confidence"].as_f64().unwrap_or(0.0),
        reason: v["reason"].as_str().unwrap_or_default().to_string(),
    })
}

// --- log trimming -------------------------------------------------------------------------------

fn strip_ansi(bytes: &[u8]) -> Vec<u8> {
    // One-pass state machine: CSI (ESC [ ... 0x40..=0x7E) and OSC (ESC ] ... BEL/ST) sequences
    // are dropped; everything else is kept, so invalid UTF-8 passes through untouched and the
    // lossy conversion happens once, after.
    #[derive(PartialEq)]
    enum State {
        Plain,
        Esc,
        Csi,
        Osc,
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut state = State::Plain;
    for &b in bytes {
        match state {
            State::Plain => {
                if b == 0x1b {
                    state = State::Esc;
                } else {
                    out.push(b);
                }
            }
            State::Esc => {
                state = if b == b'[' {
                    State::Csi
                } else if b == b']' {
                    State::Osc
                } else {
                    State::Plain
                };
            }
            State::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    state = State::Plain;
                }
            }
            State::Osc => {
                if b == 0x07 {
                    state = State::Plain;
                }
            }
        }
    }
    out
}

fn strip_log_prefixes(text: &str) -> String {
    text.lines()
        .map(|line| {
            let parts: Vec<&str> = line.splitn(4, '\t').collect();
            if parts.len() == 4 && looks_like_timestamp(parts[2]) {
                parts[3]
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Cut to `cap` bytes at a char boundary, the same shape as the product's
/// `measure::truncate_bytes`.
fn cap_bytes(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let mut end = cap;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// The failed-job log as ilogpipe receives it: ANSI and `job\tstep\ttimestamp\t` prefixes
/// stripped, the lines that show the failure kept (a `panicked` line opens a 15-line window),
/// the tail kept, all capped at [`LOG_CAP`] bytes on a char boundary.
pub fn trim_log(raw: &str) -> String {
    let cleaned = strip_log_prefixes(&String::from_utf8_lossy(&strip_ansi(raw.as_bytes())));
    let lines: Vec<&str> = cleaned.lines().collect();
    let mut keep = vec![false; lines.len()];
    for (i, line) in lines.iter().enumerate() {
        if is_failure_line(line) {
            keep[i] = true;
            if line.contains("panicked") {
                let end = (i + 1 + PANIC_WINDOW).min(lines.len());
                for slot in &mut keep[i + 1..end] {
                    *slot = true;
                }
            }
        }
    }
    let tail_start = lines.len().saturating_sub(TAIL_LINES);
    for slot in &mut keep[tail_start..] {
        *slot = true;
    }
    let selected: Vec<&str> = lines
        .iter()
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(l, _)| *l)
        .collect();
    cap_bytes(&selected.join("\n"), LOG_CAP)
}

/// Up to [`POST_MAX_LINES`] failure lines for the post body, each cut to [`POST_LINE_CAP`]
/// bytes on a char boundary.
pub fn failing_lines(trimmed: &str) -> Vec<String> {
    trimmed
        .lines()
        .filter(|l| is_failure_line(l))
        .take(POST_MAX_LINES)
        .map(|l| cap_bytes(l, POST_LINE_CAP))
        .collect()
}

const POST_MAX_LINES: usize = 5;
const POST_LINE_CAP: usize = 200;

fn sha8(sha: &str) -> String {
    sha.chars().take(8).collect()
}

/// Everything the post body quotes, so the builder stays a pure function of one struct.
pub struct PostInput<'a> {
    pub to: &'a str,
    pub branch: &'a str,
    pub sha: &'a str,
    pub headline: &'a str,
    pub failed: &'a [String],
    pub cancelled: &'a [String],
    pub failing_lines: &'a [String],
    pub url: &'a str,
}

pub fn build_post(p: &PostInput) -> String {
    let mut out = format!("To: {}\n", p.to);
    out.push_str(&format!(
        "cort CI red: {} {}, {}\n",
        p.branch,
        sha8(p.sha),
        p.headline
    ));
    let mut jobs: Vec<String> = p.failed.iter().map(|n| format!("{n} [failed]")).collect();
    jobs.extend(p.cancelled.iter().map(|n| format!("{n} [cancelled]")));
    if !jobs.is_empty() {
        out.push_str(&format!("jobs: {}\n", jobs.join(", ")));
    }
    for line in p.failing_lines {
        out.push_str(&format!("- {line}\n"));
    }
    out.push_str(&format!("{}\n", p.url));
    out
}

// --- bounded child processes --------------------------------------------------------------------

/// One external command: program, args, optional stdin, a timeout for the whole process group
/// and a stdout cap (past it the answer counts as overflowed rather than silently truncated).
#[derive(Debug, Clone)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub stdin: Option<Vec<u8>>,
    pub timeout: Duration,
    pub max_output: usize,
}

#[derive(Debug, Clone)]
pub enum CmdResult {
    Ok(Vec<u8>),
    /// Non-zero exit with whatever stderr said.
    Exit(i32, String),
    Timeout,
    /// The program could not be run at all (absent from PATH, permission refused).
    Spawn(String),
    /// stdout exceeded `max_output`; the answer is not trustworthy.
    Overflow,
}

pub trait CmdRunner {
    fn run(&self, cmd: Cmd) -> CmdResult;
}

/// SIGKILL (9) the child's whole process group: the board client and `ilogpipe` may be
/// wrappers, and nothing they started may outlive the bound. Same minimal-FFI style as the
/// product's `probe::kill_group`: one function, no libc crate. The pid-reuse window on the
/// normal-exit path is the one `probe.rs` documents and accepts.
#[cfg(unix)]
fn kill_process_group(leader: u32) {
    use std::os::raw::c_int;
    extern "C" {
        fn kill(pid: c_int, sig: c_int) -> c_int;
    }
    // SAFETY: kill(2) is an async-signal-safe syscall whose arguments are plain integers;
    // the return is deliberately ignored (ESRCH means the group is already gone).
    unsafe { kill(-(leader as c_int), 9) };
}

#[cfg(not(unix))]
fn kill_process_group(_leader: u32) {}

/// The real runner: spawns through `std::process::Command`, kills the process group at the
/// bound, and reports stdout only when the child exited 0 within it.
pub struct ProcessRunner;

impl CmdRunner for ProcessRunner {
    fn run(&self, cmd: Cmd) -> CmdResult {
        let mut command = Command::new(&cmd.program);
        command
            .args(&cmd.args)
            .stdin(if cmd.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => return CmdResult::Spawn(format!("{}: {e}", cmd.program)),
        };
        let deadline = Instant::now() + cmd.timeout;
        if let Some(input) = cmd.stdin {
            if let Some(mut stdin) = child.stdin.take() {
                std::thread::spawn(move || {
                    let _ = stdin.write_all(&input);
                });
            }
        }
        let out_pipe = child.stdout.take();
        let err_pipe = child.stderr.take();
        let cap = cmd.max_output;
        let (tx, rx) = mpsc::channel::<(Vec<u8>, Vec<u8>, bool)>();
        std::thread::spawn(move || {
            let mut kept_out: Vec<u8> = Vec::new();
            let mut kept_err: Vec<u8> = Vec::new();
            let mut overflowed = false;
            if let Some(mut pipe) = out_pipe {
                let mut buf = [0u8; 8192];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let room = cap - kept_out.len();
                            kept_out.extend_from_slice(&buf[..n.min(room)]);
                            overflowed |= n > room;
                        }
                    }
                }
            }
            if let Some(mut pipe) = err_pipe {
                let mut buf = [0u8; 8192];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let room = STDERR_CAP - kept_err.len();
                            kept_err.extend_from_slice(&buf[..n.min(room)]);
                        }
                    }
                }
            }
            let _ = tx.send((kept_out, kept_err, overflowed));
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    kill_process_group(child.id());
                    break Some(status);
                }
                Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
                _ => {
                    kill_process_group(child.id());
                    #[cfg(not(unix))]
                    let _ = child.kill();
                    let reap_by = Instant::now() + END_GRACE;
                    while Instant::now() < reap_by && !matches!(child.try_wait(), Ok(Some(_))) {
                        std::thread::sleep(POLL);
                    }
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let Some(status) = status else {
            return CmdResult::Timeout;
        };
        let (stdout, stderr, overflowed) =
            rx.recv_timeout(END_GRACE)
                .unwrap_or((Vec::new(), Vec::new(), true));
        if overflowed {
            return CmdResult::Overflow;
        }
        if !status.success() {
            return CmdResult::Exit(
                status.code().unwrap_or(-1),
                String::from_utf8_lossy(&stderr).trim().to_string(),
            );
        }
        CmdResult::Ok(stdout)
    }
}

fn describe(result: CmdResult, what: &str) -> Result<Vec<u8>, String> {
    match result {
        CmdResult::Ok(out) => Ok(out),
        CmdResult::Exit(code, stderr) => {
            Err(format!("{what}: exit {code} {stderr}").trim().to_string())
        }
        CmdResult::Timeout => Err(format!("{what}: timed out")),
        CmdResult::Spawn(e) => Err(format!("{what}: {e}")),
        CmdResult::Overflow => Err(format!("{what}: output exceeded the cap")),
    }
}

// --- the gh and board calls ---------------------------------------------------------------------

fn gh_view_cmd(run_id: u64, repo: &str) -> Cmd {
    Cmd {
        program: "gh".to_string(),
        args: vec![
            "run".into(),
            "view".into(),
            run_id.to_string(),
            "-R".into(),
            repo.into(),
            "--json".into(),
            "attempt,conclusion,headSha,headBranch,url,jobs".into(),
        ],
        stdin: None,
        timeout: GH_VIEW_BOUND,
        max_output: GH_OUTPUT_CAP,
    }
}

fn gh_log_cmd(run_id: u64, repo: &str) -> Cmd {
    Cmd {
        program: "gh".to_string(),
        args: vec![
            "run".into(),
            "view".into(),
            run_id.to_string(),
            "-R".into(),
            repo.into(),
            "--log-failed".into(),
        ],
        stdin: None,
        timeout: GH_VIEW_BOUND,
        max_output: GH_OUTPUT_CAP,
    }
}

fn gh_annotations_cmd(repo: &str, database_id: i64) -> Cmd {
    Cmd {
        program: "gh".to_string(),
        args: vec![
            "api".into(),
            format!("repos/{repo}/check-runs/{database_id}/annotations"),
        ],
        stdin: None,
        timeout: GH_API_BOUND,
        max_output: GH_OUTPUT_CAP,
    }
}

fn gh_rerun_cmd(run_id: u64, repo: &str) -> Cmd {
    Cmd {
        program: "gh".to_string(),
        args: vec![
            "run".into(),
            "rerun".into(),
            run_id.to_string(),
            "-R".into(),
            repo.into(),
            "--failed".into(),
        ],
        stdin: None,
        timeout: RERUN_BOUND,
        max_output: STDERR_CAP,
    }
}

/// `ilogpipe --json` with the trimmed log on stdin. Every failure mode collapses into
/// [`ModelInput::Failed`] with the cause named — and every one of them decides `Report`.
fn ask_ilogpipe(path: &str, input: &str, runner: &dyn CmdRunner) -> ModelInput {
    let cmd = Cmd {
        program: path.to_string(),
        args: vec!["--json".to_string()],
        stdin: Some(input.as_bytes().to_vec()),
        timeout: ILOGPIPE_BOUND,
        max_output: ILOGPIPE_OUTPUT_CAP,
    };
    match runner.run(cmd) {
        CmdResult::Ok(out) => parse_model(&out)
            .map(ModelInput::Answer)
            .unwrap_or_else(|| ModelInput::Failed("ilogpipe output unreadable".to_string())),
        CmdResult::Exit(code, stderr) => ModelInput::Failed(format!(
            "ilogpipe exited {code}{}",
            if stderr.is_empty() {
                String::new()
            } else {
                format!(": {}", cap_bytes(stderr.trim(), POST_LINE_CAP))
            }
        )),
        CmdResult::Timeout => ModelInput::Failed("ilogpipe timed out".to_string()),
        CmdResult::Spawn(_) => ModelInput::Failed("ilogpipe not found".to_string()),
        CmdResult::Overflow => ModelInput::Failed("ilogpipe output exceeded the cap".to_string()),
    }
}

fn board_post_cmd(client: &str, board: &str, file: &str) -> Cmd {
    Cmd {
        program: client.to_string(),
        args: vec![
            "board".into(),
            "post".into(),
            board.into(),
            "--file".into(),
            file.into(),
            "--author".into(),
            "ilogpipe-ci".into(),
        ],
        stdin: None,
        timeout: BOARD_BOUND,
        max_output: STDERR_CAP,
    }
}

// --- options and the subcommand -----------------------------------------------------------------

pub struct Opts {
    pub run_id: u64,
    pub repo: String,
    pub dry_run: bool,
    pub ilogpipe: String,
    pub board_client: String,
    pub board: String,
    pub to: String,
}

fn value_after(argv: &[String], i: usize, name: &str) -> Result<String, String> {
    argv.get(i + 1)
        .filter(|v| !v.is_empty() && !v.starts_with("--"))
        .cloned()
        .ok_or_else(|| format!("{name} needs a value"))
}

fn parse_opts(argv: &[String]) -> Result<Opts, String> {
    let mut opts = Opts {
        run_id: 0,
        repo: String::new(),
        dry_run: false,
        ilogpipe: "ilogpipe".to_string(),
        board_client: "llm4cc".to_string(),
        board: "claude-code".to_string(),
        to: "cortred".to_string(),
    };
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--run-id" => {
                let raw = value_after(argv, i, "--run-id")?;
                opts.run_id = raw
                    .parse::<u64>()
                    .map_err(|_| format!("--run-id {raw}: expected the numeric run id"))?;
                i += 1;
            }
            "--repo" => {
                let raw = value_after(argv, i, "--repo")?;
                if !raw.contains('/') || raw.starts_with('/') || raw.ends_with('/') {
                    return Err(format!("--repo {raw}: expected OWNER/NAME"));
                }
                opts.repo = raw;
                i += 1;
            }
            "--dry-run" => opts.dry_run = true,
            "--ilogpipe" => {
                opts.ilogpipe = value_after(argv, i, "--ilogpipe")?;
                i += 1;
            }
            "--board-client" => {
                opts.board_client = value_after(argv, i, "--board-client")?;
                i += 1;
            }
            "--board" => {
                let raw = value_after(argv, i, "--board")?;
                if raw.contains(',') || raw.contains(char::is_whitespace) {
                    return Err(format!("--board {raw}: one board name"));
                }
                opts.board = raw;
                i += 1;
            }
            "--to" => {
                let raw = value_after(argv, i, "--to")?;
                if raw.split(',').any(|n| n.trim().is_empty()) {
                    return Err(format!("--to {raw}: comma-separated names, none empty"));
                }
                opts.to = raw;
                i += 1;
            }
            other => return Err(format!("unexpected argument {other}")),
        }
        i += 1;
    }
    if opts.run_id == 0 {
        return Err("--run-id is required".to_string());
    }
    if opts.repo.is_empty() {
        return Err("--repo is required".to_string());
    }
    Ok(opts)
}

/// What one triage produced: the report value (printed as the one JSON object), the post body
/// (printed only on a dry run, posted otherwise) and the exit code.
struct Outcome {
    report: Value,
    body: Option<String>,
    exit: i32,
}

fn split_conclusions(jobs: &[JobRow]) -> (Vec<String>, Vec<JobRow>) {
    let failed: Vec<String> = jobs
        .iter()
        .filter(|j| FAILED_CONCLUSIONS.contains(&j.conclusion.as_str()))
        .map(|j| j.name.clone())
        .collect();
    let cancelled: Vec<JobRow> = jobs
        .iter()
        .filter(|j| j.conclusion == CANCELLED)
        .cloned()
        .collect();
    (failed, cancelled)
}

fn triage(opts: &Opts, runner: &dyn CmdRunner) -> Outcome {
    let mut errors: Vec<String> = Vec::new();
    let view_raw = runner.run(gh_view_cmd(opts.run_id, &opts.repo));
    let view = match describe(view_raw, "gh run view --json") {
        Ok(raw) => match parse_run_view(&raw) {
            Ok(view) => view,
            Err(e) => {
                return Outcome {
                    report: error_report(opts, &e),
                    body: None,
                    exit: 1,
                };
            }
        },
        Err(e) => {
            return Outcome {
                report: error_report(opts, &e),
                body: None,
                exit: 1,
            };
        }
    };

    let (failed, cancelled) = split_conclusions(&view.jobs);
    let mut annotations: HashMap<i64, Vec<Annotation>> = HashMap::new();
    if failed.is_empty() && !cancelled.is_empty() {
        // The annotations can only matter when nothing failed and something was cancelled. An
        // unreadable annotation set cannot confirm rule (a): the job falls to the not-matching
        // side and the run to Ignore, with the read failure recorded in errors.
        for job in &cancelled {
            let what = format!("annotations for {}", job.name);
            match describe(
                runner.run(gh_annotations_cmd(&opts.repo, job.database_id)),
                &what,
            ) {
                Ok(raw) => match parse_annotations(&raw) {
                    Ok(anns) => {
                        annotations.insert(job.database_id, anns);
                    }
                    Err(e) => errors.push(e),
                },
                Err(e) => errors.push(e),
            }
        }
    }

    let reading = read_jobs(&view.jobs, &annotations);
    let mut trimmed_log: Option<String> = None;
    let model = match reading {
        JobsReading::Failed => {
            match describe(
                runner.run(gh_log_cmd(opts.run_id, &opts.repo)),
                "gh run view --log-failed",
            ) {
                Ok(raw) => {
                    let trimmed = trim_log(&String::from_utf8_lossy(&raw));
                    trimmed_log = Some(trimmed.clone());
                    Some(ask_ilogpipe(&opts.ilogpipe, &trimmed, runner))
                }
                Err(e) => Some(ModelInput::Skipped(format!("failed log unavailable: {e}"))),
            }
        }
        _ => None,
    };
    let decision = decide(&reading, view.attempt, model.as_ref());

    let (mut reran, mut posted) = (false, false);
    let mut action_failed = false;
    let mut post_body: Option<String> = None;
    match decision.action {
        Action::Rerun => {
            if opts.dry_run {
                errors.push("dry run: rerun not performed".to_string());
            } else {
                match describe(
                    runner.run(gh_rerun_cmd(opts.run_id, &opts.repo)),
                    "gh run rerun --failed",
                ) {
                    Ok(_) => reran = true,
                    Err(e) => {
                        errors.push(e);
                        action_failed = true;
                    }
                }
            }
        }
        Action::Report => {
            // The post quotes the same trimmed log ilogpipe saw; when the log itself was
            // unavailable the lines are simply empty and the cause says why.
            let lines = failing_lines(trimmed_log.as_deref().unwrap_or(""));
            let text = build_post(&PostInput {
                to: &opts.to,
                branch: &view.head_branch,
                sha: &view.head_sha,
                headline: &decision.headline,
                failed: &failed,
                cancelled: &cancelled_names(&cancelled),
                failing_lines: &lines,
                url: &view.url,
            });
            post_body = Some(text);
            if opts.dry_run {
                errors.push("dry run: post not performed".to_string());
            } else {
                match post_to_board(opts, post_body.as_deref().unwrap_or(""), runner) {
                    Ok(()) => posted = true,
                    Err(e) => {
                        errors.push(e);
                        action_failed = true;
                    }
                }
            }
        }
        Action::Ignore => {}
    }
    let body = if opts.dry_run { post_body } else { None };

    let (verdict, confidence) = match &model {
        Some(ModelInput::Answer(a)) => (json!(a.verdict), json!(a.confidence)),
        _ => (Value::Null, Value::Null),
    };
    let mut report = json!({
        "run": opts.run_id,
        "url": view.url,
        "attempt": view.attempt,
        "decision": decision.action.name(),
        "cause": decision.cause,
        "verdict": verdict,
        "confidence": confidence,
        "posted": posted,
        "reran": reran,
        "dry_run": opts.dry_run,
        "errors": errors,
    });
    if let Some(map) = report.as_object_mut() {
        map.insert(
            "machine".to_string(),
            json!({
                "id": cort::usage::machine_id(),
                "source": cort::usage::machine_id_source(),
            }),
        );
    }
    Outcome {
        report,
        body,
        exit: i32::from(action_failed),
    }
}

fn cancelled_names(cancelled: &[JobRow]) -> Vec<String> {
    cancelled.iter().map(|j| j.name.clone()).collect()
}

fn error_report(opts: &Opts, error: &str) -> Value {
    json!({
        "run": opts.run_id,
        "decision": "error",
        "cause": error,
        "posted": false,
        "reran": false,
        "dry_run": opts.dry_run,
        "errors": [error],
        "machine": {
            "id": cort::usage::machine_id(),
            "source": cort::usage::machine_id_source(),
        },
    })
}

/// Write the body to a temp file and hand the board client the file path, exactly as the
/// client's `board post --file` interface wants; the file is removed either way.
fn post_to_board(opts: &Opts, body: &str, runner: &dyn CmdRunner) -> Result<(), String> {
    let tmp = std::env::temp_dir().join(format!("cort-evals-ci-triage-{}.txt", std::process::id()));
    let path = tmp.to_string_lossy().into_owned();
    std::fs::write(&tmp, body).map_err(|e| format!("board post: {path}: {e}"))?;
    let result = runner.run(board_post_cmd(&opts.board_client, &opts.board, &path));
    let _ = std::fs::remove_file(&tmp);
    describe(result, "board post").map(|_| ())
}

fn step_summary(report: &Value) -> String {
    let mut out = String::from("## CI triage\n\n");
    out.push_str(&format!(
        "- run: {} (attempt {})\n",
        report["url"].as_str().unwrap_or_default(),
        report["attempt"]
    ));
    out.push_str(&format!(
        "- decision: {} — {}\n",
        report["decision"].as_str().unwrap_or_default(),
        report["cause"].as_str().unwrap_or_default()
    ));
    out.push_str(&format!(
        "- reran: {}, posted: {}\n",
        report["reran"], report["posted"]
    ));
    if let Some(verdict) = report["verdict"].as_str() {
        out.push_str(&format!(
            "- ilogpipe: {verdict} (confidence {})\n",
            report["confidence"]
        ));
    }
    if let Some(errors) = report["errors"].as_array() {
        for e in errors {
            out.push_str(&format!(
                "- {}\n",
                cap_bytes(e.as_str().unwrap_or_default(), POST_LINE_CAP)
            ));
        }
    }
    out
}

/// The subcommand: parse, triage through `runner`, print the one JSON object (plus the post
/// body on a dry run), append the step summary when GitHub asks for one, and return the exit
/// code (0 carried out / dry run / ignore, 1 a needed rerun or post failed, 2 usage).
pub fn run(argv: &[String], runner: &dyn CmdRunner) -> i32 {
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let opts = match parse_opts(argv) {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            return 2;
        }
    };
    let outcome = triage(&opts, runner);
    println!(
        "{}",
        serde_json::to_string_pretty(&outcome.report).unwrap_or_default()
    );
    if let Some(body) = &outcome.body {
        println!("--- post body (dry run) ---");
        print!("{body}");
    }
    if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
        {
            let _ = writeln!(file, "{}", step_summary(&outcome.report));
        }
    }
    outcome.exit
}

// ------------------------------------------------------------------------------------------------
// tests — stub runners and injected outcomes only; nothing here reaches the network
// ------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Scripted outcomes, popped in call order (the subcommand's call order is deterministic),
    /// with every call recorded so tests can assert on the exact commands and stdin.
    struct FakeRunner {
        outcomes: Mutex<VecDeque<CmdResult>>,
        calls: Mutex<Vec<Cmd>>,
        posts: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        fn new(outcomes: Vec<CmdResult>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into_iter().collect()),
                calls: Mutex::new(Vec::new()),
                posts: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<Cmd> {
            self.calls.lock().unwrap().clone()
        }

        fn programs(&self) -> Vec<String> {
            self.calls().iter().map(|c| c.program.clone()).collect()
        }

        fn args_of(&self, program: &str) -> Vec<Vec<String>> {
            self.calls()
                .iter()
                .filter(|c| c.program == program)
                .map(|c| c.args.clone())
                .collect()
        }
    }

    impl CmdRunner for FakeRunner {
        fn run(&self, cmd: Cmd) -> CmdResult {
            // A board post is recognized by its verb, so the fake can keep the body it was
            // handed before the real caller removes the temp file.
            if cmd.args.first().map(String::as_str) == Some("board") {
                if let Some(path) = cmd.args.iter().position(|a| a == "--file").and_then(|i| {
                    cmd.args
                        .get(i + 1)
                        .map(|p| std::fs::read_to_string(p).unwrap_or_default())
                }) {
                    self.posts.lock().unwrap().push(path);
                }
            }
            self.calls.lock().unwrap().push(cmd);
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted outcomes ran out; the call order changed")
        }
    }

    fn ok(bytes: &str) -> CmdResult {
        CmdResult::Ok(bytes.as_bytes().to_vec())
    }

    fn v(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    fn job(db: i64, name: &str, conclusion: &str) -> JobRow {
        JobRow {
            database_id: db,
            name: name.to_string(),
            conclusion: conclusion.to_string(),
        }
    }

    fn run_view_json(jobs: &str, attempt: u64) -> String {
        format!(
            r#"{{"attempt":{attempt},"conclusion":"failure","headSha":"517e3609deadbeefcafe","headBranch":"master","url":"https://example/acts/runs/42","jobs":[{jobs}]}}"#
        )
    }

    // -- decide -----------------------------------------------------------------------------------

    #[test]
    fn runner_unavailable_reruns_without_asking_a_model() {
        let d = decide(&JobsReading::RunnerUnavailable, 1, None);
        assert_eq!(d.action, Action::Rerun);
        assert_eq!(d.cause, "runner unavailable");
    }

    #[test]
    fn a_rerun_on_attempt_three_or_later_becomes_a_report_naming_the_cause() {
        for attempt in [3u64, 4] {
            let d = decide(&JobsReading::RunnerUnavailable, attempt, None);
            assert_eq!(d.action, Action::Report, "attempt {attempt}");
            assert!(d.cause.contains("runner unavailable"), "{}", d.cause);
            assert!(
                d.cause.contains(&format!("attempt {attempt}")),
                "{}",
                d.cause
            );
        }
        let model = ModelInput::Answer(ModelAnswer {
            verdict: "RETRYABLE".to_string(),
            confidence: 0.7,
            reason: String::new(),
        });
        let d = decide(&JobsReading::Failed, 3, Some(&model));
        assert_eq!(d.action, Action::Report);
        assert!(d.cause.contains("ilogpipe: RETRYABLE"), "{}", d.cause);
    }

    #[test]
    fn attempt_two_is_still_rerunnable() {
        let model = ModelInput::Answer(ModelAnswer {
            verdict: "RETRYABLE".to_string(),
            confidence: 0.9,
            reason: String::new(),
        });
        for (reading, attempt) in [
            (&JobsReading::RunnerUnavailable, 2u64),
            (&JobsReading::Failed, 2),
        ] {
            let d = decide(reading, attempt, Some(&model));
            assert_eq!(d.action, Action::Rerun);
        }
    }

    #[test]
    fn nothing_failed_is_ignored() {
        let d = decide(&JobsReading::NothingFailed, 1, None);
        assert_eq!(d.action, Action::Ignore);
    }

    #[test]
    fn retryable_reruns_and_every_other_verdict_reports_with_the_verdict_as_headline() {
        for verdict in ["OK", "ATTENTION", "BLOCK"] {
            let model = ModelInput::Answer(ModelAnswer {
                verdict: verdict.to_string(),
                confidence: 0.5,
                reason: String::new(),
            });
            let d = decide(&JobsReading::Failed, 1, Some(&model));
            assert_eq!(d.action, Action::Report, "{verdict}");
            assert_eq!(d.headline, verdict);
            assert!(d.cause.contains(verdict), "{}", d.cause);
        }
        let retryable = ModelInput::Answer(ModelAnswer {
            verdict: "RETRYABLE".to_string(),
            confidence: 0.7656,
            reason: String::new(),
        });
        let d = decide(&JobsReading::Failed, 1, Some(&retryable));
        assert_eq!(d.action, Action::Rerun);
        assert_eq!(d.cause, "ilogpipe: RETRYABLE");
    }

    #[test]
    fn a_failed_or_skipped_or_absent_model_reports_the_reason() {
        for model in [
            ModelInput::Failed("ilogpipe timed out".to_string()),
            ModelInput::Skipped(
                "failed log unavailable: gh run view --log-failed: exit 1".to_string(),
            ),
            ModelInput::Failed("ilogpipe not found".to_string()),
        ] {
            let d = decide(&JobsReading::Failed, 1, Some(&model));
            assert_eq!(d.action, Action::Report, "{}", model_input_kind(&model));
            assert!(!d.cause.is_empty());
        }
        let d = decide(&JobsReading::Failed, 1, None);
        assert_eq!(d.action, Action::Report);
        assert_eq!(d.cause, "ilogpipe unavailable");
    }

    fn model_input_kind(m: &ModelInput) -> &'static str {
        match m {
            ModelInput::Answer(_) => "answer",
            ModelInput::Failed(_) => "failed",
            ModelInput::Skipped(_) => "skipped",
        }
    }

    // -- read_jobs --------------------------------------------------------------------------------

    fn anns(messages: &[&str]) -> Vec<Annotation> {
        messages
            .iter()
            .map(|m| Annotation {
                message: m.to_string(),
            })
            .collect()
    }

    #[test]
    fn a_failed_job_decides_failed_even_with_cancelled_jobs_beside_it() {
        let jobs = vec![
            job(1, "cort (macos-latest)", "cancelled"),
            job(2, "cort (ubuntu-latest)", "failure"),
        ];
        // The annotations of the cancelled job say runner-unavailable; a failed job still wins.
        let mut map = HashMap::new();
        map.insert(1, anns(&["The job has not been acquired by a runner."]));
        assert_eq!(read_jobs(&jobs, &map), JobsReading::Failed);
    }

    #[test]
    fn every_cancelled_job_marked_not_acquired_is_runner_unavailable() {
        let jobs = vec![
            job(1, "cort (macos-latest)", "cancelled"),
            job(2, "cort-evals (macos-latest)", "cancelled"),
            job(3, "cort (ubuntu-latest)", "success"),
        ];
        let mut map = HashMap::new();
        map.insert(1, anns(&["The job has not been acquired by a runner."]));
        map.insert(2, anns(&["This job was not acquired by a runner."]));
        assert_eq!(read_jobs(&jobs, &map), JobsReading::RunnerUnavailable);
    }

    #[test]
    fn a_person_or_concurrency_cancelled_job_is_ignored() {
        for wording in [
            "Canceling since a higher priority waiting request for refs/heads/master exists",
            "The operation was canceled.",
        ] {
            let jobs = vec![job(1, "cort (macos-latest)", "cancelled")];
            let mut map = HashMap::new();
            map.insert(1, anns(&[wording]));
            assert_eq!(
                read_jobs(&jobs, &map),
                JobsReading::NothingFailed,
                "wording {wording}"
            );
        }
    }

    #[test]
    fn a_cancelled_job_without_annotations_is_ignored() {
        // No annotations at all, or none that name a runner: rule (a) is not confirmed, and a
        // person's cancel must never rerun itself.
        let jobs = vec![job(1, "cort (macos-latest)", "cancelled")];
        assert_eq!(
            read_jobs(&jobs, &HashMap::new()),
            JobsReading::NothingFailed
        );
        let mut map = HashMap::new();
        map.insert(1, Vec::new());
        assert_eq!(read_jobs(&jobs, &map), JobsReading::NothingFailed);
    }

    #[test]
    fn one_mixed_cancelled_job_breaks_the_runner_unavailable_reading() {
        let jobs = vec![
            job(1, "cort (macos-latest)", "cancelled"),
            job(2, "cort-evals (macos-latest)", "cancelled"),
        ];
        let mut map = HashMap::new();
        map.insert(1, anns(&["The job has not been acquired by a runner."]));
        map.insert(2, anns(&["The operation was canceled."]));
        assert_eq!(read_jobs(&jobs, &map), JobsReading::NothingFailed);
    }

    #[test]
    fn an_empty_run_is_ignored_and_timed_out_counts_as_failed() {
        assert_eq!(read_jobs(&[], &HashMap::new()), JobsReading::NothingFailed);
        let jobs = vec![
            job(1, "cort (macos-latest)", "success"),
            job(2, "cort (ubuntu-latest)", "timed_out"),
        ];
        assert_eq!(read_jobs(&jobs, &HashMap::new()), JobsReading::Failed);
        let startup = vec![job(2, "cort (ubuntu-latest)", "startup_failure")];
        assert_eq!(read_jobs(&startup, &HashMap::new()), JobsReading::Failed);
    }

    #[test]
    fn the_run_conclusion_is_never_consulted() {
        // The measured shape: run-level `failure`, macOS jobs cancelled with the
        // runner-unavailable annotations, everything else success.
        let jobs = vec![
            job(1, "cort (macos-latest)", "cancelled"),
            job(2, "cort (ubuntu-latest)", "success"),
        ];
        let mut map = HashMap::new();
        map.insert(1, anns(&["The job has not been acquired by a runner."]));
        assert_eq!(read_jobs(&jobs, &map), JobsReading::RunnerUnavailable);
    }

    #[test]
    fn annotation_wordings_are_matched_case_insensitively() {
        for marker in RUNNER_UNAVAILABLE_MARKERS {
            assert!(
                says_runner_unavailable(&format!("Prefix text: {marker}.")),
                "marker {marker}"
            );
            assert!(says_runner_unavailable(&format!(
                "{}!",
                marker.to_uppercase()
            )));
        }
        assert!(!says_runner_unavailable("the job has not been started"));
    }

    // -- log trimming -----------------------------------------------------------------------------

    #[test]
    fn ansi_codes_and_the_gh_log_prefix_are_stripped() {
        let raw = "cort (macos-latest)\tcargo test\t2026-12-17T08:41:29.1234567Z\t\x1b[31merror\x1b[0m[E0308]: mismatched types\nplain line without any prefix\n";
        let trimmed = trim_log(raw);
        assert!(
            trimmed.contains("error[E0308]: mismatched types"),
            "{trimmed}"
        );
        assert!(!trimmed.contains('\x1b'), "{trimmed}");
        assert!(!trimmed.contains("2026-12-17T08"), "{trimmed}");
        assert!(
            trimmed.contains("plain line without any prefix"),
            "{trimmed}"
        );
    }

    #[test]
    fn a_line_whose_tabs_are_not_the_gh_prefix_survives_intact() {
        // Three tabs but no timestamp in field three: not a gh prefix, keep the line whole.
        let trimmed = trim_log("a\tb\tc\t d");
        assert!(trimmed.contains("a\tb\tc\t d"), "{trimmed}");
    }

    #[test]
    fn a_panicked_line_opens_a_fifteen_line_window() {
        // 60 context lines, so the always-kept tail (last 30) cannot mask the window's edge.
        let mut lines: Vec<String> = vec!["thread 'main' panicked at 'boom'".to_string()];
        for i in 0..60 {
            lines.push(format!("context line {i}"));
        }
        let trimmed = trim_log(&lines.join("\n"));
        assert!(trimmed.contains("panicked at"), "{trimmed}");
        assert!(trimmed.contains("context line 14"), "{trimmed}");
        assert!(!trimmed.contains("context line 15"), "{trimmed}");
    }

    #[test]
    fn the_tail_is_kept_even_when_no_line_matches() {
        let lines: Vec<String> = (0..80).map(|i| format!("quiet line {i}")).collect();
        let trimmed = trim_log(&lines.join("\n"));
        assert!(trimmed.contains("quiet line 79"), "{trimmed}");
        assert!(trimmed.contains("quiet line 50"), "{trimmed}");
        assert!(!trimmed.contains("quiet line 20"), "{trimmed}");
    }

    #[test]
    fn the_cap_cuts_at_a_char_boundary_and_never_exceeds_8192() {
        let hit = "FAILED garbled 語".repeat(600);
        let joined: Vec<String> = vec![hit]
            .into_iter()
            .chain((0..40).map(|i| format!("error tail {i} 語言文字列")))
            .collect();
        let joined = joined.join("\n");
        assert!(joined.len() > LOG_CAP);
        let trimmed = trim_log(&joined);
        assert!(trimmed.len() <= LOG_CAP, "{}", trimmed.len());
        assert!(trimmed.is_char_boundary(trimmed.len()));
        assert!(trimmed.contains("FAILED"), "{trimmed}");
    }

    #[test]
    fn failure_line_predicates_match_the_documented_tokens() {
        for line in [
            "test tests::a_thing ... FAILED",
            "thread 'tests' panicked at 'assertion failed'",
            "error[E0308]: mismatched types",
            "##[error]Process completed with exit code 1.",
        ] {
            assert!(is_failure_line(line), "{line}");
        }
        assert!(!is_failure_line("running 42 tests"));
        assert!(!is_failure_line("Compiling cort v0.1.0"));
    }

    #[test]
    fn failing_lines_takes_at_most_five_each_cut_to_200_bytes() {
        let long: String = "error ".repeat(60); // 360 bytes
        let mut trimmed = long.clone();
        for i in 0..7 {
            trimmed.push_str(&format!("\nFAILED number {i} 語"));
        }
        let lines = failing_lines(&trimmed);
        assert_eq!(lines.len(), POST_MAX_LINES);
        for l in &lines {
            assert!(l.len() <= POST_LINE_CAP, "{}", l.len());
            assert!(l.is_char_boundary(l.len()));
        }
    }

    // -- model parsing ----------------------------------------------------------------------------

    #[test]
    fn parses_the_real_ilogpipe_output_shape() {
        let raw = r#"{"verdict":"RETRYABLE","confidence":0.7656,"probabilities":{"OK":0.1,"RETRYABLE":0.7656},"model":"x/y","truncated":false,"reason":"network flake"}"#;
        let answer = parse_model(raw.as_bytes()).expect("parses");
        assert_eq!(answer.verdict, "RETRYABLE");
        assert!((answer.confidence - 0.7656).abs() < 1e-9);
        assert_eq!(answer.reason, "network flake");
    }

    #[test]
    fn an_unknown_verdict_or_bad_json_is_unreadable() {
        assert!(parse_model(br#"{"verdict":"MAYBE"}"#).is_none());
        assert!(parse_model(br#"{"confidence":0.5}"#).is_none());
        assert!(parse_model(b"not json at all").is_none());
    }

    #[test]
    fn every_ilogpipe_failure_mode_maps_to_a_named_failed_input() {
        for (result, needle) in [
            (CmdResult::Exit(1, "boom".into()), "ilogpipe exited 1"),
            (CmdResult::Timeout, "ilogpipe timed out"),
            (
                CmdResult::Spawn("ilogpipe: not found".into()),
                "ilogpipe not found",
            ),
            (CmdResult::Overflow, "ilogpipe output exceeded the cap"),
        ] {
            let fake = FakeRunner::new(vec![result]);
            let input = ask_ilogpipe("ilogpipe", "some log", &fake);
            match input {
                ModelInput::Failed(why) => assert!(why.contains(needle), "{why}"),
                other => panic!("expected Failed({needle}), got {other:?}"),
            }
        }
    }

    #[test]
    fn the_trimmed_log_is_what_reaches_ilogpipe_stdin() {
        let raw = "j\ts\t2026-12-17T08:41:29.1Z\t\x1b[31mFAILED\x1b[0m real\n";
        let fake = FakeRunner::new(vec![ok(
            r#"{"verdict":"RETRYABLE","confidence":0.7,"reason":""}"#,
        )]);
        let input = ask_ilogpipe("ilogpipe", &trim_log(raw), &fake);
        assert!(matches!(input, ModelInput::Answer(_)));
        let call = &fake.calls()[0];
        assert_eq!(call.program, "ilogpipe");
        assert_eq!(call.args, vec!["--json".to_string()]);
        let stdin = String::from_utf8(call.stdin.clone().unwrap()).unwrap();
        assert!(stdin.contains("FAILED real"), "{stdin}");
        assert!(!stdin.contains('\x1b'), "{stdin}");
        assert!(!stdin.contains("2026-12-17T08"), "{stdin}");
    }

    // -- the post ---------------------------------------------------------------------------------

    #[test]
    fn the_post_quotes_to_title_headline_jobs_lines_and_url() {
        let failed = vec!["cort (ubuntu-latest)".to_string()];
        let cancelled = vec!["cort (macos-latest)".to_string()];
        let lines = vec!["error[E0308]: mismatched types".to_string()];
        let body = build_post(&PostInput {
            to: "cortred,jade",
            branch: "master",
            sha: "517e3609deadbeef",
            headline: "ATTENTION",
            failed: &failed,
            cancelled: &cancelled,
            failing_lines: &lines,
            url: "https://example/acts/runs/42",
        });
        let first = body.lines().next().unwrap();
        assert_eq!(first, "To: cortred,jade");
        assert!(
            body.contains("cort CI red: master 517e3609, ATTENTION"),
            "{body}"
        );
        assert!(
            body.contains("jobs: cort (ubuntu-latest) [failed], cort (macos-latest) [cancelled]"),
            "{body}"
        );
        assert!(body.contains("- error[E0308]: mismatched types"), "{body}");
        assert!(
            body.trim_end().ends_with("https://example/acts/runs/42"),
            "{body}"
        );
    }

    #[test]
    fn the_headline_is_the_cause_when_no_verdict_was_available() {
        let body = build_post(&PostInput {
            to: "cortred",
            branch: "master",
            sha: "517e3609",
            headline: "attempt 3 reached, not rerunning: ilogpipe: RETRYABLE",
            failed: &["cort (ubuntu-latest)".to_string()],
            cancelled: &[],
            failing_lines: &[],
            url: "https://example/acts/runs/42",
        });
        assert!(
            body.contains("cort CI red: master 517e3609, attempt 3 reached"),
            "{body}"
        );
    }

    // -- the subcommand, through an injected runner ------------------------------------------------

    fn args(values: &[&str]) -> Vec<String> {
        // main() strips the subcommand name before run() sees the argv; the tests keep the
        // familiar `["ci-triage", ...]` shape and drop it here.
        let values = values.strip_prefix(&["ci-triage"]).unwrap_or(values);
        values.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_runner_unavailable_run_reruns_only_the_failed_jobs() {
        let view = run_view_json(
            r#"{"databaseId":101,"name":"cort (macos-latest)","conclusion":"cancelled"},{"databaseId":102,"name":"cort-evals (macos-latest)","conclusion":"cancelled"},{"databaseId":103,"name":"cort (ubuntu-latest)","conclusion":"success"}"#,
            1,
        );
        let anns =
            r#"[{"level":"warning","message":"The job has not been acquired by a runner."}]"#;
        let fake = FakeRunner::new(vec![ok(&view), ok(anns), ok(anns), ok("rerun scheduled\n")]);
        let code = run(
            &args(&[
                "ci-triage",
                "--run-id",
                "42",
                "--repo",
                "yanggf8/cortexyoung",
            ]),
            &fake,
        );
        assert_eq!(code, 0);
        assert_eq!(
            fake.programs(),
            v(&["gh", "gh", "gh", "gh"]),
            "view, two annotation reads, one rerun"
        );
        let rerun = fake.args_of("gh")[3].clone();
        assert_eq!(
            rerun,
            v(&[
                "run",
                "rerun",
                "42",
                "-R",
                "yanggf8/cortexyoung",
                "--failed"
            ])
        );
    }

    #[test]
    fn a_person_cancelled_run_is_ignored_without_any_side_effect() {
        let view = run_view_json(
            r#"{"databaseId":101,"name":"cort (macos-latest)","conclusion":"cancelled"}"#,
            1,
        );
        let fake = FakeRunner::new(vec![
            ok(&view),
            ok(
                r#"[{"level":"warning","message":"Canceling since a higher priority waiting request exists"}]"#,
            ),
        ]);
        let code = run(
            &args(&["ci-triage", "--run-id", "42", "--repo", "o/r"]),
            &fake,
        );
        assert_eq!(code, 0);
        assert_eq!(fake.programs(), v(&["gh", "gh"]));
    }

    #[test]
    fn a_failed_run_with_retryable_reruns_and_carries_the_verdict() {
        let view = run_view_json(
            r#"{"databaseId":1,"name":"cort (ubuntu-latest)","conclusion":"failure"}"#,
            1,
        );
        let fake = FakeRunner::new(vec![
            ok(&view),
            ok("job\tstep\t2026-12-17T08:41:29.1Z\terror: network\n"),
            ok(r#"{"verdict":"RETRYABLE","confidence":0.7656,"reason":"net flake"}"#),
            ok(""),
        ]);
        let code = run(
            &args(&["ci-triage", "--run-id", "42", "--repo", "o/r"]),
            &fake,
        );
        assert_eq!(code, 0);
        assert_eq!(fake.programs(), v(&["gh", "gh", "ilogpipe", "gh"]));
    }

    #[test]
    fn dry_run_reports_the_post_body_and_neither_reruns_nor_posts() {
        let view = run_view_json(
            r#"{"databaseId":1,"name":"cort (ubuntu-latest)","conclusion":"failure"}"#,
            1,
        );
        let fake = FakeRunner::new(vec![
            ok(&view),
            ok("job\tstep\t2026-12-17T08:41:29.1Z\tFAILED tests::a\n"),
            ok(r#"{"verdict":"ATTENTION","confidence":0.6,"reason":"real bug"}"#),
        ]);
        let code = run(
            &args(&["ci-triage", "--run-id", "42", "--repo", "o/r", "--dry-run"]),
            &fake,
        );
        assert_eq!(code, 0);
        // view, log, ilogpipe — no rerun, no board call.
        assert_eq!(fake.programs(), v(&["gh", "gh", "ilogpipe"]));
        assert!(fake.posts.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_post_exits_one() {
        let view = run_view_json(
            r#"{"databaseId":1,"name":"cort (ubuntu-latest)","conclusion":"failure"}"#,
            1,
        );
        let fake = FakeRunner::new(vec![
            ok(&view),
            ok("job\tstep\t2026-12-17T08:41:29.1Z\tFAILED tests::a\n"),
            ok(r#"{"verdict":"OK","confidence":0.9,"reason":"real bug"}"#),
            CmdResult::Exit(1, "board unreachable".into()),
        ]);
        let code = run(
            &args(&["ci-triage", "--run-id", "42", "--repo", "o/r"]),
            &fake,
        );
        assert_eq!(code, 1);
        assert_eq!(fake.programs(), v(&["gh", "gh", "ilogpipe", "llm4cc"]));
        let post = fake.args_of("llm4cc")[0].clone();
        assert_eq!(post[..4], v(&["board", "post", "claude-code", "--file"]));
        assert_eq!(post[5..], v(&["--author", "ilogpipe-ci"]));
    }

    #[test]
    fn the_board_post_carries_the_built_body() {
        let view = run_view_json(
            r#"{"databaseId":1,"name":"cort (ubuntu-latest)","conclusion":"failure"}"#,
            3, // attempt 3: a capped rerun reports without a model verdict
        );
        let fake = FakeRunner::new(vec![
            ok(&view),
            ok("job\tstep\t2026-12-17T08:41:29.1Z\tFAILED tests::a\n"),
            ok(r#"{"verdict":"RETRYABLE","confidence":0.8,"reason":""}"#),
            ok("posted"),
        ]);
        let code = run(
            &args(&[
                "ci-triage",
                "--run-id",
                "42",
                "--repo",
                "o/r",
                "--to",
                "cortred,jade",
            ]),
            &fake,
        );
        assert_eq!(code, 0);
        let posts = fake.posts.lock().unwrap();
        let body = posts.first().expect("the post body reached --file");
        assert!(body.starts_with("To: cortred,jade\n"), "{body}");
        assert!(
            body.contains("cort CI red: master 517e3609, attempt 3 reached, not rerunning: ilogpipe: RETRYABLE"),
            "{body}"
        );
        assert!(body.contains("cort (ubuntu-latest) [failed]"), "{body}");
        assert!(body.contains("- FAILED tests::a"), "{body}");
    }

    #[test]
    fn a_failed_rerun_exits_one() {
        let view = run_view_json(
            r#"{"databaseId":1,"name":"cort (macos-latest)","conclusion":"cancelled"}"#,
            1,
        );
        let fake = FakeRunner::new(vec![
            ok(&view),
            ok(r#"[{"message":"The job has not been acquired by a runner."}]"#),
            CmdResult::Exit(1, "rerun refused".into()),
        ]);
        let code = run(
            &args(&["ci-triage", "--run-id", "42", "--repo", "o/r"]),
            &fake,
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn a_run_that_cannot_be_read_exits_one() {
        let fake = FakeRunner::new(vec![CmdResult::Exit(1, "run not found".into())]);
        let code = run(
            &args(&["ci-triage", "--run-id", "42", "--repo", "o/r"]),
            &fake,
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn a_failed_log_fetch_still_reports_without_asking_the_model() {
        let view = run_view_json(
            r#"{"databaseId":1,"name":"cort (ubuntu-latest)","conclusion":"failure"}"#,
            1,
        );
        let fake = FakeRunner::new(vec![
            ok(&view),
            CmdResult::Exit(1, "no log".into()),
            ok("posted"),
        ]);
        let code = run(
            &args(&["ci-triage", "--run-id", "42", "--repo", "o/r"]),
            &fake,
        );
        assert_eq!(code, 0);
        // view, failed log, board post — ilogpipe was never asked.
        assert_eq!(fake.programs(), v(&["gh", "gh", "llm4cc"]));
    }

    #[test]
    fn an_unreadable_annotation_set_falls_to_ignore_and_records_the_error() {
        let view = run_view_json(
            r#"{"databaseId":101,"name":"cort (macos-latest)","conclusion":"cancelled"}"#,
            1,
        );
        let fake = FakeRunner::new(vec![ok(&view), CmdResult::Timeout]);
        let code = run(
            &args(&["ci-triage", "--run-id", "42", "--repo", "o/r"]),
            &fake,
        );
        // Ignore exits 0; the recorded error says the annotations could not be read.
        assert_eq!(code, 0);
        assert_eq!(fake.programs(), v(&["gh", "gh"]));
    }

    #[test]
    fn usage_errors_exit_two() {
        let fake = FakeRunner::new(vec![]);
        for bad in [
            vec!["ci-triage"],
            vec!["ci-triage", "--repo", "o/r"],
            vec!["ci-triage", "--run-id", "abc", "--repo", "o/r"],
            vec!["ci-triage", "--run-id", "42"],
            vec!["ci-triage", "--run-id", "42", "--repo", "norepo"],
            vec!["ci-triage", "--run-id", "42", "--repo", "o/r", "--bogus"],
            vec![
                "ci-triage",
                "--run-id",
                "42",
                "--repo",
                "o/r",
                "--board",
                "a,b",
            ],
            vec![
                "ci-triage",
                "--run-id",
                "42",
                "--repo",
                "o/r",
                "--to",
                "a,,b",
            ],
            vec!["ci-triage", "--run-id", "--repo", "o/r"],
        ] {
            assert_eq!(run(&args(&bad), &fake), 2, "args {bad:?}");
        }
    }

    #[test]
    fn help_prints_the_usage_and_exits_zero_without_any_call() {
        let fake = FakeRunner::new(vec![]);
        assert_eq!(run(&args(&["--help"]), &fake), 0);
        assert!(fake.calls().is_empty());
    }

    // -- the real runner, against platform binaries only -------------------------------------------

    fn platform(bin: &str) -> Option<String> {
        crate::arms::resolve_binary(bin)
    }

    #[test]
    fn a_hanging_child_is_killed_at_the_bound() {
        let Some(sleep) = platform("sleep") else {
            eprintln!("SKIP: sleep is not on PATH");
            return;
        };
        let started = Instant::now();
        let result = ProcessRunner.run(Cmd {
            program: sleep,
            args: vec!["30".to_string()],
            stdin: None,
            timeout: Duration::from_millis(300),
            max_output: 1024,
        });
        assert!(matches!(result, CmdResult::Timeout), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_plain_command_roundtrips_stdin_and_a_non_zero_exit_is_reported() {
        let Some(cat) = platform("cat") else {
            eprintln!("SKIP: cat is not on PATH");
            return;
        };
        let result = ProcessRunner.run(Cmd {
            program: cat,
            args: vec![],
            stdin: Some(b"roundtrip".to_vec()),
            timeout: Duration::from_secs(10),
            max_output: 1024,
        });
        match result {
            CmdResult::Ok(out) => assert_eq!(out, b"roundtrip"),
            other => panic!("expected Ok, got {other:?}"),
        }
        let Some(false_) = platform("false") else {
            eprintln!("SKIP: false is not on PATH");
            return;
        };
        let result = ProcessRunner.run(Cmd {
            program: false_,
            args: vec![],
            stdin: None,
            timeout: Duration::from_secs(10),
            max_output: 1024,
        });
        match result {
            CmdResult::Exit(1, _) => {}
            other => panic!("expected Exit(1), got {other:?}"),
        }
    }

    #[test]
    fn a_program_that_does_not_exist_is_a_spawn_error() {
        let result = ProcessRunner.run(Cmd {
            program: "definitely-not-a-program-cort-evals".to_string(),
            args: vec![],
            stdin: None,
            timeout: Duration::from_secs(5),
            max_output: 1024,
        });
        assert!(matches!(result, CmdResult::Spawn(_)), "{result:?}");
    }

    #[test]
    fn an_output_over_the_cap_overflows_rather_than_truncates() {
        let Some(cat) = platform("cat") else {
            eprintln!("SKIP: cat is not on PATH");
            return;
        };
        let result = ProcessRunner.run(Cmd {
            program: cat,
            args: vec![],
            stdin: Some(vec![b'x'; 4096]),
            timeout: Duration::from_secs(10),
            max_output: 16,
        });
        assert!(matches!(result, CmdResult::Overflow), "{result:?}");
    }
}
