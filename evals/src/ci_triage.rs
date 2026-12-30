//! `cort-evals ci-triage` — notice a red `ci` run and rerun the transient ones.
//!
//! The contract with `ci.yml`: its result is never altered. This tool can *rerun* a run
//! (`gh run rerun --failed`, GitHub then decides the conclusions again) or *report* it (one
//! AI-Board post); it can never turn red into green, and it never comments on a run. The one
//! rule above all the others: **a red run ends in a rerun, a report or a red triage job; it is
//! ignored only when a person's or a concurrency group's cancel is positively recognised.**
//!
//! Before anything else the target run is verified (`verify_run`, read with
//! `gh api repos/REPO/actions/runs/ID`): workflow path, event `push`, head repository equal to
//! `--repo`, status `completed`, conclusion neither success nor skipped. Anything else is a
//! refusal (exit 2) that reads no log and reruns and posts nothing; both entry paths (the
//! `workflow_run` trigger and the dispatch) pass through it.
//!
//! The decision is read from the run's **jobs**, never from the run-level conclusion: a
//! measured run (2026-12-17, this repo) whose macOS jobs were never picked up by a runner has
//! run-level conclusion `failure` while those jobs are `cancelled` with 0 steps and the others
//! `success`. Each such job carries exactly two check-run annotations (10 runs, 14 jobs, all
//! identical): a `failure` one, "The job was not acquired by Runner of type hosted even after
//! multiple attempts", and a `notice` about macOS capacity. Decision table (`decide` over
//! `read_jobs`):
//!
//! | jobs say                                                | action                            |
//! |---------------------------------------------------------|-----------------------------------|
//! | no job failed; every cancelled job has an annotation containing "not acquired by" and "runner" | Rerun("runner unavailable") on attempt 1-2, no model asked |
//! | nothing failed; every cancelled job has an annotation naming a person's or a concurrency group's cancel | Ignore |
//! | nothing failed, anything else cancelled (no / unreadable / unknown annotations, or a mix) | Report("cancelled, cause unknown") |
//! | no jobs, a job without id/name/conclusion, an unknown conclusion, or a red run no job explains | Report("run state undetermined") |
//! | some job failed, ilogpipe says RETRYABLE                | Rerun("ilogpipe: RETRYABLE") on attempt 1 only, plus a board note naming the failing tests |
//! | some job failed, ilogpipe says anything else, or was absent/timed out/unreadable | Report |
//! | any Rerun beyond its attempt limit, or with an unreadable attempt | Report naming the cause |
//!
//! Immediately before a rerun the attempt is read again; if it moved, someone else reran the
//! run and nothing is done. A rerun command that fails is reported to the board with that fact
//! and exits 1. A `gh run view` that cannot be read posts that the triage could not read the
//! run and exits 1.
//!
//! Everything from GitHub, the log or a child process that reaches a post, the step summary or
//! stdout is one line (`one_line`): control characters and Unicode line separators become
//! spaces, an `@` before a word character gets a zero-width space, and log excerpts are shown
//! inside backticks. Child stderr is never quoted; failures are described by fixed words.
//!
//! Credentials: every child starts from a cleared environment plus `PATH` and `HOME` and gets
//! only its own secret (`gh`: `GH_TOKEN`; `ilogpipe`: `OPENROUTER_API_KEY` and `M4M_TABLE`). The
//! board client gets a private temporary `HOME` holding `.secrets` (mode 600) built from
//! `AI_BOARD_KEY` for that one post and removed afterwards, so `ilogpipe` can never read it.
//!
//! Every child process runs under [`Cmd::timeout`] and its whole process group is killed at that
//! bound; stdout and stderr are drained at the same time.
//!
//! The model never reads log text. ilogpipe's stdin is a summary (`build_summary`, at most
//! [`MODEL_INPUT_CAP`] bytes) made only of fixed wording and numbers: the attempt, counts of
//! succeeded/failed/cancelled jobs, per failed job its platform (linux, macos, other) and failed
//! step (installer, fmt, clippy, test, release build, shellcheck, smoke, other — mapped from the
//! step conclusions in the `jobs` JSON, not from the log's step column, which is often
//! `UNKNOWN STEP`), and counts of the failed log by category (`count_log`: failed tests,
//! panics, compile and lint errors, format differences, timeouts, network errors, out of disk,
//! killed or out of memory, runner lost; zeros stated). No test name, path, message, branch,
//! title or any other string from GitHub or the log is copied into it; the report records it as
//! `model_input`. The board post still quotes failing test and error lines (`failing_lines`).
//!
//! The bounds below are chosen against the workflow job's `timeout-minutes: 20`, first cut —
//! none is measured yet (AGENTS.md on time budgets applies when one of them starts to bite).

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const USAGE: &str = "usage: cort-evals ci-triage --run-id ID --repo OWNER/NAME [--workflow PATH] [--dry-run] [--ilogpipe PATH] [--board-client PATH] [--board NAME] [--to NAME[,NAME]]  (triage one completed `ci` run: verifies it first (workflow path, event push, head repository, completed, not successful; otherwise exit 2 and nothing else), reads it and its failed log with gh (GH_TOKEN from the environment), decides from the jobs — never the run conclusion — whether to rerun the failed jobs (runner-unavailable cancellations on attempt 1-2, an ilogpipe RETRYABLE on attempt 1 with a board note) or report to the board, and does only that; a cancelled run is ignored only when a person's or a concurrency cancel is recognised. --ilogpipe (default: ilogpipe on PATH) gets a summary on stdin (fixed wording and counts only, at most 2048 bytes; no log text, names or paths) under a 60 s bound and answers one JSON object with verdict OK|RETRYABLE|ATTENTION|BLOCK; anything but RETRYABLE, and every failure mode, is a report. Default --workflow is .github/workflows/ci.yml, --board-client llm4cc on PATH (it gets a private HOME with .secrets built from AI_BOARD_KEY), --board claude-code, --to cortred. --dry-run prints the decision and the post body (a JSON string field) and does nothing. Exit 0: carried out, dry run or ignore; 1: a rerun or post was needed and failed, or the run could not be read; 2: usage or the run is not triageable)";

// --- bounds ------------------------------------------------------------------------------------

/// `gh run view` (the `--json` read and the `--log-failed` read; the log can be large).
const GH_VIEW_BOUND: Duration = Duration::from_secs(120);
/// One `gh api` read (run metadata, check-run annotations) or the attempt re-read.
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

/// The workflow file a triaged run must come from.
pub const DEFAULT_WORKFLOW: &str = ".github/workflows/ci.yml";
/// A runner-unavailable rerun is allowed on these attempts and no later.
pub const RUNNER_RERUN_MAX_ATTEMPT: u64 = 2;
/// A model-driven rerun is allowed on the first attempt only.
pub const MODEL_RERUN_MAX_ATTEMPT: u64 = 1;
/// Job conclusions that count as "some job failed". `failure` is the common one; `timed_out`
/// and `startup_failure` are failures GitHub reports per job, not cancellations.
const FAILED_CONCLUSIONS: [&str; 3] = ["failure", "timed_out", "startup_failure"];
/// Conclusions that explain nothing by themselves.
const QUIET_CONCLUSIONS: [&str; 2] = ["success", "skipped"];
const CANCELLED: &str = "cancelled";
/// A cancelled job whose annotation contains every one of these, case-insensitively, was never
/// picked up by a runner. Measured wording on 14 jobs of 10 runs: "The job was not acquired by
/// Runner of type hosted even after multiple attempts".
const RUNNER_UNAVAILABLE_ALL_OF: [&str; 2] = ["not acquired by", "runner"];
/// Annotation wordings that name a deliberate cancel, matched as case-insensitive substrings:
/// a higher priority waiting request is what a newer run of the same concurrency group causes.
/// A person's cancel is recognised separately (`canceled by @<login>`, see
/// [`says_deliberate_cancel`]). The concurrency wording is measured (claudecat run
/// 49475703249: "Canceling since a higher priority waiting request for CI-refs/heads/main
/// exists"); a person's cancel has no real sample yet. Anything else, "canceled by the
/// runner" included, is reported.
const DELIBERATE_CANCEL_MARKERS: &[&str] = &["canceling since a higher priority waiting request"];
const ILOGPIPE_VERDICTS: [&str; 4] = ["OK", "RETRYABLE", "ATTENTION", "BLOCK"];

// --- log constants ----------------------------------------------------------------------------

/// The model's whole input, at most. The text is fixed vocabulary and numbers, so it is far
/// below this; the bound is a backstop.
pub const MODEL_INPUT_CAP: usize = 2048;
/// Failed jobs listed one by one in the model input; the rest are counted.
const SUMMARY_JOBS_LISTED: usize = 8;

/// The `gh` log prefix is `job\tstep\ttimestamp<space>message`; the timestamp is ISO-8601 UTC.
fn looks_like_timestamp(field: &str) -> bool {
    let b = field.as_bytes();
    b.len() >= 19 && b[4] == b'-' && b[7] == b'-' && field.contains('T') && field.ends_with('Z')
}

/// One log line, `gh`'s prefix removed: two tabs, then the timestamp (a BOM may precede it on
/// the first line of a job), then ONE space, then the message. A line that does not have that
/// shape is returned whole.
fn strip_log_prefix(line: &str) -> &str {
    let line = line.trim_start_matches('\u{feff}');
    let mut parts = line.splitn(3, '\t');
    if let (Some(_job), Some(_step), Some(rest)) = (parts.next(), parts.next(), parts.next()) {
        let rest = rest.trim_start_matches('\u{feff}');
        let (stamp, message) = rest.split_once(' ').unwrap_or((rest, ""));
        if looks_like_timestamp(stamp) {
            return message;
        }
    }
    line
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineKind {
    /// `test NAME ... FAILED`
    TestFailed,
    /// `thread 'NAME' (pid) panicked at file:line:col:`
    Panic,
    /// `error:`, `error[E...]`, `##[error]` at the start of the message.
    Generic,
}

fn failure_kind(line: &str) -> Option<LineKind> {
    let t = line.trim_end();
    // A passing or ignored test is never a failure, whatever its name says.
    if t.ends_with("... ok") || t.ends_with("... ignored") {
        return None;
    }
    if t.starts_with("test ") && t.contains("... ignored") {
        return None;
    }
    if t.starts_with("test ") && t.ends_with("... FAILED") {
        return Some(LineKind::TestFailed);
    }
    if t.contains("panicked at") {
        return Some(LineKind::Panic);
    }
    if t.starts_with("error:") || t.starts_with("error[") || t.starts_with("##[error]") {
        return Some(LineKind::Generic);
    }
    None
}

/// `test NAME ... FAILED` -> `NAME`.
fn failed_test_name(line: &str) -> Option<&str> {
    line.trim_end()
        .strip_prefix("test ")?
        .strip_suffix(" ... FAILED")
}

/// `thread 'NAME' (pid) panicked at ...` -> `NAME`.
fn panic_thread_name(line: &str) -> Option<&str> {
    let rest = line.split_once("thread '")?.1;
    Some(rest.split_once('\'')?.0)
}

// --- the model's input: a summary, never log text -------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Installer,
    Fmt,
    Clippy,
    Test,
    ReleaseBuild,
    Shellcheck,
    Smoke,
    Other,
}

impl StepKind {
    fn word(self) -> &'static str {
        match self {
            StepKind::Installer => "installer",
            StepKind::Fmt => "fmt",
            StepKind::Clippy => "clippy",
            StepKind::Test => "test",
            StepKind::ReleaseBuild => "release build",
            StepKind::Shellcheck => "shellcheck",
            StepKind::Smoke => "smoke",
            StepKind::Other => "other",
        }
    }
}

/// A step name from the job's `steps` mapped to the fixed vocabulary; the name itself goes no
/// further. The names are `ci.yml`'s (checked against run 49989789979's steps): anything not
/// recognised, including the "ensure rustfmt + clippy" toolchain step, is `other`.
pub fn step_kind(name: &str) -> StepKind {
    let n = name.to_lowercase();
    if n.starts_with("ensure ") {
        StepKind::Other
    } else if n.contains("installer") || n.starts_with("install shellcheck") {
        StepKind::Installer
    } else if n.contains("rustfmt") {
        StepKind::Fmt
    } else if n.contains("clippy") {
        StepKind::Clippy
    } else if n.contains("cargo test") {
        StepKind::Test
    } else if n.contains("release build") {
        StepKind::ReleaseBuild
    } else if n.contains("shellcheck") {
        StepKind::Shellcheck
    } else if n.contains("smoke") {
        StepKind::Smoke
    } else {
        StepKind::Other
    }
}

fn platform_word(job_name: &str) -> &'static str {
    let n = job_name.to_lowercase();
    if n.contains("ubuntu") || n.contains("linux") {
        "linux"
    } else if n.contains("macos") {
        "macos"
    } else {
        "other"
    }
}

/// What the failed log holds, by fixed category: counts only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogCounts {
    pub lines: usize,
    pub failed_tests: usize,
    pub panics: usize,
    pub compile_errors: usize,
    pub lint_errors: usize,
    pub format_diffs: usize,
    pub timeouts: usize,
    pub network_errors: usize,
    pub out_of_disk: usize,
    pub killed: usize,
    pub runner_lost: usize,
}

/// A libtest line or a line that is only a test's result: its name is free text and must never
/// count as an infrastructure signal ("test network_timeout ... ok").
fn is_test_line(line: &str) -> bool {
    let t = line.trim_end();
    t.starts_with("test ") || t.ends_with("... ok") || t.ends_with("... ignored")
}

/// `needle` followed by a status that means a server problem: 429 or 5xx.
fn has_http_server_error(lower: &str) -> bool {
    [
        "returned error: ",
        "http error ",
        "http status ",
        "status code: ",
        "http/1.1 ",
        "http/2 ",
    ]
    .iter()
    .any(|needle| {
        lower.match_indices(needle).any(|(at, _)| {
            let digits: String = lower[at + needle.len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.len() == 3 && (digits == "429" || digits.starts_with('5'))
        })
    })
}

fn says_network_error(lower: &str) -> bool {
    [
        "connection reset",
        "connection refused",
        "could not resolve host",
        "failed to lookup address",
        "temporary failure in name resolution",
        "ssl_error",
        "ssl connect error",
        "tls handshake",
        "certificate verify failed",
    ]
    .iter()
    .any(|m| lower.contains(m))
        || has_http_server_error(lower)
}

/// Count the failed log by category. Each line counts in at most one category, from the line
/// forms that mean it; test lines count only as failed tests (a passing test whose name says
/// "timeout" or "network" counts as nothing). Reuses the prefix stripping and the line
/// classifier of the post.
pub fn count_log(raw: &str) -> LogCounts {
    let lines = clean_lines(raw);
    let mut counts = LogCounts {
        lines: lines.len(),
        ..LogCounts::default()
    };
    // Where infrastructure words are only quoted text: inside a rustfmt diff, and from a test's
    // `---- NAME stdout ----` header or a `panicked at` line to the end of that failures
    // section (`failures:`, the result line, or the next test binary).
    let mut in_diff = false;
    let mut in_test_output = false;
    // A tool's own diagnostic and the lines hanging under it (`Caused by:` and its indented
    // text); one diagnostic counts once however many of its lines carry a marker.
    let mut in_diagnostic = false;
    let mut diagnostic_counted = false;
    for line in &lines {
        let in_diff_now = in_diff && line.starts_with([' ', '+', '-']);
        in_diff = in_diff_now;
        if line.starts_with("---- ") && line.ends_with(" ----") {
            in_test_output = true;
        } else if line == "failures:"
            || line.starts_with("test result:")
            || line.trim_start().starts_with("Running ")
            || line.starts_with("Doc-tests ")
        {
            in_test_output = false;
        }
        match failure_kind(line) {
            Some(LineKind::TestFailed) => {
                // Every result line counts (one test failing on two platforms is two); only
                // the post deduplicates names.
                counts.failed_tests += 1;
                continue;
            }
            Some(LineKind::Panic) => {
                counts.panics += 1;
                in_test_output = true;
                continue;
            }
            _ => {}
        }
        if is_test_line(line) || line.starts_with("thread '") || in_diff_now {
            in_diagnostic = false;
            continue;
        }
        let lower = line.to_lowercase();
        let own_diagnostic = ["error:", "##[error]", "curl:", "fatal:", "ssh:"]
            .iter()
            .any(|p| lower.starts_with(p))
            || lower.starts_with("warning: spurious network error");
        let hanging = in_diagnostic
            && (line == "Caused by:" || line.starts_with([' ', '\t']) || line.is_empty());
        if own_diagnostic {
            in_diagnostic = true;
            diagnostic_counted = false;
        } else if !hanging {
            in_diagnostic = false;
        }
        let t = line.trim_start();
        if line.starts_with("error[E") {
            counts.compile_errors += 1;
        } else if t.starts_with("= note:") && (t.contains("`-D ") || t.contains("#[deny(")) {
            counts.lint_errors += 1;
        } else if line.starts_with("Diff in ") {
            counts.format_diffs += 1;
            in_diff = true;
        } else if (own_diagnostic || hanging) && !in_test_output && !diagnostic_counted {
            let hit = if lower.contains("no space left on device") {
                counts.out_of_disk += 1;
                true
            } else if lower.contains("received a shutdown signal")
                || lower.contains("lost communication with the server")
            {
                counts.runner_lost += 1;
                true
            } else if lower.contains("signal: 9")
                || lower.contains("sigkill")
                || lower.contains("out of memory")
                || lower.contains("cannot allocate memory")
                || lower.contains("memory allocation of")
            {
                counts.killed += 1;
                true
            } else if lower.contains("exceeded the maximum execution time")
                || lower.contains("timed out")
                || lower.contains("timeout")
            {
                counts.timeouts += 1;
                true
            } else if says_network_error(&lower) {
                counts.network_errors += 1;
                true
            } else {
                false
            };
            diagnostic_counted |= hit;
        }
    }
    counts
}

/// The text ilogpipe reads: fixed wording, numbers and vocabulary words only, the same shape
/// every time. Nothing from GitHub or the log is copied into it (no names, paths, messages,
/// branch or title); zero counts are stated so an absence is visible.
pub fn build_summary(attempt: Option<u64>, jobs: &[JobRow], counts: &LogCounts) -> String {
    let count = |c: &str| jobs.iter().filter(|j| j.conclusion == c).count();
    let failed: Vec<&JobRow> = jobs
        .iter()
        .filter(|j| FAILED_CONCLUSIONS.contains(&j.conclusion.as_str()))
        .collect();
    let mut out = String::from("CI run summary.\n");
    match attempt {
        Some(n) => out.push_str(&format!("Attempt: {n}.\n")),
        None => out.push_str("Attempt: unknown.\n"),
    }
    out.push_str(&format!(
        "Jobs: {} succeeded, {} failed, {} cancelled.\n",
        count("success"),
        failed.len(),
        count(CANCELLED)
    ));
    for (i, job) in failed.iter().take(SUMMARY_JOBS_LISTED).enumerate() {
        let step = job
            .failed_steps
            .first()
            .copied()
            .unwrap_or(StepKind::Other)
            .word();
        out.push_str(&format!(
            "Failed job {}: platform {}, failed step {}.\n",
            i + 1,
            platform_word(&job.name),
            step
        ));
    }
    if failed.len() > SUMMARY_JOBS_LISTED {
        out.push_str(&format!(
            "Failed jobs not listed: {}.\n",
            failed.len() - SUMMARY_JOBS_LISTED
        ));
    }
    out.push_str(&format!("Failed log lines examined: {}.\n", counts.lines));
    out.push_str(&format!(
        "Failed log counts: failed tests {}, panics {}, compile errors {}, lint errors {}, format differences {}, timeouts {}, network errors {}, out of disk {}, killed or out of memory {}, runner lost or shut down {}.\n",
        counts.failed_tests,
        counts.panics,
        counts.compile_errors,
        counts.lint_errors,
        counts.format_diffs,
        counts.timeouts,
        counts.network_errors,
        counts.out_of_disk,
        counts.killed,
        counts.runner_lost
    ));
    cap_bytes(&out, MODEL_INPUT_CAP)
}

// --- one-line text -------------------------------------------------------------------------------

/// Free text from GitHub, the log or a child as one inert line: control characters and Unicode
/// line separators become spaces and an `@` before a word character gets a zero-width space,
/// so a post can neither break its own layout nor mention anyone.
pub fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            out.push(' ');
        } else if c == '@' {
            out.push('@');
            if chars
                .peek()
                .is_some_and(|n| n.is_alphanumeric() || *n == '_')
            {
                out.push('\u{200b}');
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A log excerpt: one line inside backticks, any backtick of its own replaced.
pub fn excerpt(text: &str) -> String {
    format!("`{}`", one_line(text).replace('`', "'"))
}

// --- run and job views --------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRow {
    pub database_id: i64,
    pub name: String,
    pub conclusion: String,
    /// The failed steps of the job, already mapped to the fixed vocabulary (never the names).
    pub failed_steps: Vec<StepKind>,
}

#[derive(Debug, Clone)]
pub struct RunView {
    /// `None` unless the data holds a positive integer.
    pub attempt: Option<u64>,
    /// Recorded, deliberately never consulted: the measured run had conclusion `failure` while
    /// its macOS jobs were `cancelled` with 0 steps — the jobs are the truth, not this.
    pub conclusion: String,
    pub head_sha: String,
    pub head_branch: String,
    pub url: String,
    pub jobs: Vec<JobRow>,
    /// Jobs that lacked an id, a name or a conclusion; never dropped silently.
    pub malformed_jobs: usize,
}

/// The run's own metadata as `gh api repos/REPO/actions/runs/ID` returns it.
#[derive(Debug, Clone, Default)]
pub struct RunMeta {
    pub path: String,
    pub event: String,
    pub status: String,
    pub conclusion: String,
    pub head_repository: String,
}

/// What the run's own jobs say, before any model is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobsReading {
    /// Nothing failed; every cancelled job was never acquired by a runner.
    RunnerUnavailable,
    /// Nothing failed; every cancelled job was cancelled by a person or by concurrency.
    Deliberate,
    /// Nothing failed; something cancelled whose cause the annotations do not settle.
    CancelledUnknown,
    /// The data cannot explain the red run (the reason is a fixed phrase).
    Undetermined(&'static str),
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
    /// A model-driven rerun also posts a board note, so a flaky test that passes the second
    /// time is still seen.
    pub note: bool,
}

#[derive(Debug, Clone)]
pub struct Annotation {
    pub message: String,
}

// --- the pure decision --------------------------------------------------------------------------

fn says_runner_unavailable(message: &str) -> bool {
    let lower = message.to_lowercase();
    RUNNER_UNAVAILABLE_ALL_OF.iter().all(|m| lower.contains(m))
}

fn says_deliberate_cancel(message: &str) -> bool {
    let lower = message.to_lowercase();
    if DELIBERATE_CANCEL_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    // "The run was canceled by @<login>": the `@` must be followed by an actual login.
    ["canceled by @", "cancelled by @"].iter().any(|m| {
        lower
            .match_indices(m)
            .any(|(at, _)| lower[at + m.len()..].starts_with(|c: char| c.is_ascii_alphanumeric()))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelKind {
    RunnerUnavailable,
    Deliberate,
    Unknown,
}

/// One cancelled job, classified from its annotations alone (the other annotations do not
/// matter: the measured jobs carry a capacity notice beside the failure). A job's step count is
/// supporting evidence only and never consulted.
fn classify_cancel(annotations: &[Annotation]) -> CancelKind {
    if annotations
        .iter()
        .any(|a| says_runner_unavailable(&a.message))
    {
        CancelKind::RunnerUnavailable
    } else if annotations
        .iter()
        .any(|a| says_deliberate_cancel(&a.message))
    {
        CancelKind::Deliberate
    } else {
        CancelKind::Unknown
    }
}

/// Read the jobs into a [`JobsReading`]. Pure: the annotations are passed in, fetched by the
/// caller only when they can matter (nothing failed, something cancelled). A job whose
/// annotations were unreadable is simply absent from the map and reads as unknown.
pub fn read_jobs(
    jobs: &[JobRow],
    malformed_jobs: usize,
    annotations: &HashMap<i64, Vec<Annotation>>,
) -> JobsReading {
    if jobs.is_empty() && malformed_jobs == 0 {
        return JobsReading::Undetermined("no jobs in the run");
    }
    if malformed_jobs > 0 {
        return JobsReading::Undetermined("a job lacks its id, name or conclusion");
    }
    let known = |c: &str| {
        FAILED_CONCLUSIONS.contains(&c) || QUIET_CONCLUSIONS.contains(&c) || c == CANCELLED
    };
    if jobs.iter().any(|j| !known(&j.conclusion)) {
        return JobsReading::Undetermined("a job has an unknown conclusion");
    }
    if jobs
        .iter()
        .any(|j| FAILED_CONCLUSIONS.contains(&j.conclusion.as_str()))
    {
        return JobsReading::Failed;
    }
    let cancelled: Vec<&JobRow> = jobs.iter().filter(|j| j.conclusion == CANCELLED).collect();
    if cancelled.is_empty() {
        return JobsReading::Undetermined("the run is red but no job explains it");
    }
    let kinds: Vec<CancelKind> = cancelled
        .iter()
        .map(|j| {
            annotations
                .get(&j.database_id)
                .map_or(CancelKind::Unknown, |a| classify_cancel(a))
        })
        .collect();
    if kinds.iter().all(|k| *k == CancelKind::RunnerUnavailable) {
        JobsReading::RunnerUnavailable
    } else if kinds.iter().all(|k| *k == CancelKind::Deliberate) {
        JobsReading::Deliberate
    } else {
        JobsReading::CancelledUnknown
    }
}

fn report(cause: impl Into<String>, headline: impl Into<String>) -> Decision {
    Decision {
        action: Action::Report,
        cause: cause.into(),
        headline: headline.into(),
        note: false,
    }
}

fn rerun_or_report(cause: &str, attempt: Option<u64>, max_attempt: u64, note: bool) -> Decision {
    match attempt {
        None => {
            let why = format!("attempt unreadable, not rerunning: {cause}");
            report(why.clone(), why)
        }
        Some(n) if n > max_attempt => {
            let why = format!("attempt {n} reached, not rerunning: {cause}");
            report(why.clone(), why)
        }
        Some(_) => Decision {
            action: Action::Rerun,
            cause: cause.to_string(),
            headline: cause.to_string(),
            note,
        },
    }
}

/// The decision, a pure function: jobs reading, run attempt (`None` when the data held no
/// positive integer), and what the model step produced (`None` only when the reading never
/// asked for a model).
pub fn decide(reading: &JobsReading, attempt: Option<u64>, model: Option<&ModelInput>) -> Decision {
    match reading {
        JobsReading::RunnerUnavailable => rerun_or_report(
            "runner unavailable",
            attempt,
            RUNNER_RERUN_MAX_ATTEMPT,
            false,
        ),
        JobsReading::Deliberate => Decision {
            action: Action::Ignore,
            cause: String::new(),
            headline: String::new(),
            note: false,
        },
        JobsReading::CancelledUnknown => {
            report("cancelled, cause unknown", "cancelled, cause unknown")
        }
        JobsReading::Undetermined(why) => report(
            format!("run state undetermined: {why}"),
            "run state undetermined",
        ),
        JobsReading::Failed => match model {
            Some(ModelInput::Answer(answer)) if answer.verdict == "RETRYABLE" => rerun_or_report(
                "ilogpipe: RETRYABLE",
                attempt,
                MODEL_RERUN_MAX_ATTEMPT,
                true,
            ),
            Some(ModelInput::Answer(answer)) => report(
                format!("ilogpipe: {}", answer.verdict),
                answer.verdict.clone(),
            ),
            Some(ModelInput::Failed(why)) | Some(ModelInput::Skipped(why)) => {
                report(why.clone(), why.clone())
            }
            None => report("ilogpipe unavailable", "ilogpipe unavailable"),
        },
    }
}

/// Is the run one this tool may triage at all? `Err` carries the refusal, a fixed phrase.
pub fn verify_run(meta: &RunMeta, repo: &str, workflow: &str) -> Result<(), String> {
    // A non-push run's path carries `@<ref>`; the file part is what names the workflow.
    let file = meta.path.split('@').next().unwrap_or_default();
    if file != workflow {
        return Err(format!("workflow is not {workflow}"));
    }
    if meta.event != "push" {
        return Err("event is not push".to_string());
    }
    if !meta.head_repository.eq_ignore_ascii_case(repo) {
        return Err("head repository is not the target repository".to_string());
    }
    if meta.status != "completed" {
        return Err("run is not completed".to_string());
    }
    if meta.conclusion.is_empty() || QUIET_CONCLUSIONS.contains(&meta.conclusion.as_str()) {
        return Err("run did not fail".to_string());
    }
    Ok(())
}

// --- parsing the gh answers ---------------------------------------------------------------------

pub fn parse_run_meta(raw: &[u8]) -> Result<RunMeta, String> {
    let v: Value = serde_json::from_slice(raw)
        .map_err(|_| "gh api run returned unparseable output".to_string())?;
    let field = |value: &Value| value.as_str().unwrap_or_default().to_string();
    Ok(RunMeta {
        path: field(&v["path"]),
        event: field(&v["event"]),
        status: field(&v["status"]),
        conclusion: field(&v["conclusion"]),
        head_repository: field(&v["head_repository"]["full_name"]),
    })
}

pub fn parse_run_view(raw: &[u8]) -> Result<RunView, String> {
    let v: Value = serde_json::from_slice(raw)
        .map_err(|_| "gh run view --json returned unparseable output".to_string())?;
    let str_field = |key: &str| v[key].as_str().unwrap_or_default().to_string();
    let mut jobs = Vec::new();
    let mut malformed_jobs = 0;
    for j in v["jobs"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let id = j["databaseId"].as_i64();
        let name = j["name"].as_str().filter(|n| !n.is_empty());
        let conclusion = j["conclusion"].as_str().filter(|c| !c.is_empty());
        match (id, name, conclusion) {
            (Some(database_id), Some(name), Some(conclusion)) => jobs.push(JobRow {
                database_id,
                name: name.to_string(),
                conclusion: conclusion.to_string(),
                failed_steps: j["steps"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .filter(|st| matches!(st["conclusion"].as_str(), Some("failure" | "timed_out")))
                    .map(|st| step_kind(st["name"].as_str().unwrap_or_default()))
                    .collect(),
            }),
            _ => malformed_jobs += 1,
        }
    }
    Ok(RunView {
        attempt: v["attempt"].as_u64().filter(|a| *a > 0),
        conclusion: str_field("conclusion"),
        head_sha: str_field("headSha"),
        head_branch: str_field("headBranch"),
        url: str_field("url"),
        jobs,
        malformed_jobs,
    })
}

/// The attempt alone, as the pre-rerun re-read returns it.
pub fn parse_attempt(raw: &[u8]) -> Option<u64> {
    let v: Value = serde_json::from_slice(raw).ok()?;
    v["attempt"].as_u64().filter(|a| *a > 0)
}

pub fn parse_annotations(raw: &[u8]) -> Result<Vec<Annotation>, String> {
    let v: Value = serde_json::from_slice(raw)
        .map_err(|_| "annotations returned unparseable output".to_string())?;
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

// --- log cleaning -------------------------------------------------------------------------------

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

/// The log's messages, one per line: ANSI removed, `gh`'s prefix and any BOM stripped.
fn clean_lines(raw: &str) -> Vec<String> {
    String::from_utf8_lossy(&strip_ansi(raw.as_bytes()))
        .lines()
        .map(|l| strip_log_prefix(l).to_string())
        .collect()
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

const POST_MAX_LINES: usize = 5;
const POST_LINE_CAP: usize = 200;

/// Up to [`POST_MAX_LINES`] failure lines for the post body, each cut to [`POST_LINE_CAP`]
/// bytes on a char boundary: failing test names first (each once), then a panic only when its
/// thread is not a test already named, then generic errors.
pub fn failing_lines(raw: &str) -> Vec<String> {
    let cleaned = clean_lines(raw);
    let lines: Vec<&str> = cleaned.iter().map(String::as_str).collect();
    let mut out: Vec<&str> = Vec::new();
    let mut named: HashSet<&str> = HashSet::new();
    for line in &lines {
        if failure_kind(line) == Some(LineKind::TestFailed) {
            if let Some(name) = failed_test_name(line) {
                if named.insert(name) {
                    out.push(line);
                }
            }
        }
    }
    for line in &lines {
        if failure_kind(line) == Some(LineKind::Panic) {
            let thread = panic_thread_name(line).unwrap_or(line);
            if named.insert(thread) {
                out.push(line);
            }
        }
    }
    let mut generic: HashSet<&str> = HashSet::new();
    for line in &lines {
        if failure_kind(line) == Some(LineKind::Generic) && generic.insert(line) {
            out.push(line);
        }
    }
    out.into_iter()
        .take(POST_MAX_LINES)
        .map(|l| cap_bytes(l, POST_LINE_CAP))
        .collect()
}

fn sha8(sha: &str) -> String {
    sha.chars().take(8).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostKind {
    /// A red run reported: `cort CI red: ...`.
    Red,
    /// A run rerun on a model verdict, noted so a flaky test is still seen: `cort CI rerun: ...`.
    Rerun,
}

/// Everything the post body quotes, so the builder stays a pure function of one struct.
pub struct PostInput<'a> {
    pub kind: PostKind,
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
    let word = match p.kind {
        PostKind::Red => "red",
        PostKind::Rerun => "rerun",
    };
    let mut out = format!("To: {}\n", one_line(p.to));
    out.push_str(&format!(
        "cort CI {word}: {} {}, {}\n",
        one_line(p.branch),
        one_line(&sha8(p.sha)),
        one_line(p.headline)
    ));
    let mut jobs: Vec<String> = p
        .failed
        .iter()
        .map(|n| format!("{} [failed]", excerpt(n)))
        .collect();
    jobs.extend(
        p.cancelled
            .iter()
            .map(|n| format!("{} [cancelled]", excerpt(n))),
    );
    if !jobs.is_empty() {
        out.push_str(&format!("jobs: {}\n", jobs.join(", ")));
    }
    for line in p.failing_lines {
        out.push_str(&format!("- {}\n", excerpt(line)));
    }
    if p.kind == PostKind::Rerun {
        out.push_str(
            "the run was rerun (failed jobs only); a test named above may pass the second time\n",
        );
    }
    out.push_str(&format!("{}\n", one_line(p.url)));
    out
}

/// The post for a run `gh run view` could not read: no branch, no sha, a fixed description.
pub fn build_unreadable_post(to: &str, repo: &str, run_id: u64) -> String {
    format!(
        "To: {}\ncort CI red: run {run_id} of {}, triage could not read the run\nhttps://github.com/{}/actions/runs/{run_id}\n",
        one_line(to),
        one_line(repo),
        one_line(repo),
    )
}

// --- bounded child processes --------------------------------------------------------------------

/// One external command: program, args, optional stdin, the environment it gets (and nothing
/// else), a timeout for the whole process group and a stdout cap (past it the answer counts as
/// overflowed rather than silently truncated).
#[derive(Debug, Clone)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub stdin: Option<Vec<u8>>,
    pub timeout: Duration,
    pub max_output: usize,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub enum CmdResult {
    Ok(Vec<u8>),
    /// Non-zero exit; the captured stderr is kept here for a caller that wants it and is never
    /// quoted by this module.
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

/// Read a pipe to its end on its own thread, keeping at most `cap` bytes and noting whether
/// more arrived. Reading continues past the cap (discarding) so the child never blocks on a
/// full pipe. One thread per pipe: a child that fills stderr first must not wait on a reader
/// that is still draining stdout.
fn drain<R: Read + Send + 'static>(pipe: Option<R>, cap: usize) -> mpsc::Receiver<(Vec<u8>, bool)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut kept: Vec<u8> = Vec::new();
        let mut overflowed = false;
        if let Some(mut pipe) = pipe {
            let mut buf = [0u8; 8192];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = cap - kept.len();
                        kept.extend_from_slice(&buf[..n.min(room)]);
                        overflowed |= n > room;
                    }
                }
            }
        }
        let _ = tx.send((kept, overflowed));
    });
    rx
}

/// The real runner: spawns through `std::process::Command` with a cleared environment plus
/// `cmd.env`, kills the process group at the bound, and reports stdout only when the child
/// exited 0 within it.
pub struct ProcessRunner;

impl CmdRunner for ProcessRunner {
    fn run(&self, cmd: Cmd) -> CmdResult {
        let mut command = Command::new(&cmd.program);
        command
            .args(&cmd.args)
            .env_clear()
            .envs(cmd.env.iter().map(|(k, v)| (k, v)))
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
        let out_rx = drain(child.stdout.take(), cmd.max_output);
        let err_rx = drain(child.stderr.take(), STDERR_CAP);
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
        let (stdout, overflowed) = out_rx.recv_timeout(END_GRACE).unwrap_or((Vec::new(), true));
        let (stderr, _) = err_rx
            .recv_timeout(END_GRACE)
            .unwrap_or((Vec::new(), false));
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

/// A failure as a fixed description: the program's own words (its stderr, an OS error text)
/// are deliberately left out, because they end up in posts and summaries.
fn describe(result: CmdResult, what: &str) -> Result<Vec<u8>, String> {
    match result {
        CmdResult::Ok(out) => Ok(out),
        CmdResult::Exit(code, _) => Err(format!("{what}: exit {code}")),
        CmdResult::Timeout => Err(format!("{what}: timed out")),
        CmdResult::Spawn(_) => Err(format!("{what}: could not be started")),
        CmdResult::Overflow => Err(format!("{what}: output exceeded the cap")),
    }
}

// --- the environment each child gets ----------------------------------------------------------------

/// The parent's variables this module may hand on, read once. Tests build one by hand.
#[derive(Debug, Clone, Default)]
pub struct Env {
    pub path: Option<String>,
    pub home: Option<String>,
    pub gh_token: Option<String>,
    pub openrouter_api_key: Option<String>,
    pub m4m_table: Option<String>,
    pub ai_board_key: Option<String>,
}

impl Env {
    pub fn from_process() -> Self {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Self {
            path: get("PATH"),
            home: get("HOME"),
            gh_token: get("GH_TOKEN"),
            openrouter_api_key: get("OPENROUTER_API_KEY"),
            m4m_table: get("M4M_TABLE"),
            ai_board_key: get("AI_BOARD_KEY"),
        }
    }

    fn base(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Some(p) = &self.path {
            out.push(("PATH".to_string(), p.clone()));
        }
        if let Some(h) = &self.home {
            out.push(("HOME".to_string(), h.clone()));
        }
        out
    }

    /// `gh` gets `GH_TOKEN` and nothing else secret.
    fn gh(&self) -> Vec<(String, String)> {
        let mut out = self.base();
        if let Some(t) = &self.gh_token {
            out.push(("GH_TOKEN".to_string(), t.clone()));
        }
        out
    }

    /// `ilogpipe` gets the model key and its table, never the board key.
    fn model(&self) -> Vec<(String, String)> {
        let mut out = self.base();
        if let Some(k) = &self.openrouter_api_key {
            out.push(("OPENROUTER_API_KEY".to_string(), k.clone()));
        }
        if let Some(t) = &self.m4m_table {
            out.push(("M4M_TABLE".to_string(), t.clone()));
        }
        out
    }

    /// The board client gets a private `HOME` and no other secret.
    fn board(&self, home: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Some(p) = &self.path {
            out.push(("PATH".to_string(), p.clone()));
        }
        out.push(("HOME".to_string(), home.to_string()));
        out
    }
}

// --- the gh and board calls ---------------------------------------------------------------------

fn gh_cmd(args: Vec<String>, timeout: Duration, max_output: usize, env: &Env) -> Cmd {
    Cmd {
        program: "gh".to_string(),
        args,
        stdin: None,
        timeout,
        max_output,
        env: env.gh(),
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| s.to_string()).collect()
}

fn gh_meta_cmd(run_id: u64, repo: &str, env: &Env) -> Cmd {
    gh_cmd(
        vec![
            "api".to_string(),
            format!("repos/{repo}/actions/runs/{run_id}"),
        ],
        GH_API_BOUND,
        GH_OUTPUT_CAP,
        env,
    )
}

fn gh_view_cmd(run_id: u64, repo: &str, fields: &str, env: &Env) -> Cmd {
    let mut args = strings(&["run", "view"]);
    args.extend([
        run_id.to_string(),
        "-R".to_string(),
        repo.to_string(),
        "--json".to_string(),
        fields.to_string(),
    ]);
    let timeout = if fields == "attempt" {
        GH_API_BOUND
    } else {
        GH_VIEW_BOUND
    };
    gh_cmd(args, timeout, GH_OUTPUT_CAP, env)
}

fn gh_log_cmd(run_id: u64, repo: &str, env: &Env) -> Cmd {
    let mut args = strings(&["run", "view"]);
    args.extend([
        run_id.to_string(),
        "-R".to_string(),
        repo.to_string(),
        "--log-failed".to_string(),
    ]);
    gh_cmd(args, GH_VIEW_BOUND, GH_OUTPUT_CAP, env)
}

fn gh_annotations_cmd(repo: &str, database_id: i64, env: &Env) -> Cmd {
    gh_cmd(
        vec![
            "api".to_string(),
            format!("repos/{repo}/check-runs/{database_id}/annotations"),
        ],
        GH_API_BOUND,
        GH_OUTPUT_CAP,
        env,
    )
}

fn gh_rerun_cmd(run_id: u64, repo: &str, env: &Env) -> Cmd {
    let mut args = strings(&["run", "rerun"]);
    args.extend([
        run_id.to_string(),
        "-R".to_string(),
        repo.to_string(),
        "--failed".to_string(),
    ]);
    gh_cmd(args, RERUN_BOUND, STDERR_CAP, env)
}

/// `ilogpipe --json` with the summary on stdin. Every failure mode collapses into
/// [`ModelInput::Failed`] with the cause named in fixed words — and every one of them decides
/// `Report`.
fn ask_ilogpipe(path: &str, input: &str, runner: &dyn CmdRunner, env: &Env) -> ModelInput {
    let cmd = Cmd {
        program: path.to_string(),
        args: vec!["--json".to_string()],
        stdin: Some(input.as_bytes().to_vec()),
        timeout: ILOGPIPE_BOUND,
        max_output: ILOGPIPE_OUTPUT_CAP,
        env: env.model(),
    };
    match runner.run(cmd) {
        CmdResult::Ok(out) => parse_model(&out)
            .map(ModelInput::Answer)
            .unwrap_or_else(|| ModelInput::Failed("ilogpipe output unreadable".to_string())),
        CmdResult::Exit(code, _) => ModelInput::Failed(format!("ilogpipe exited {code}")),
        CmdResult::Timeout => ModelInput::Failed("ilogpipe timed out".to_string()),
        CmdResult::Spawn(_) => ModelInput::Failed("ilogpipe not found".to_string()),
        CmdResult::Overflow => ModelInput::Failed("ilogpipe output exceeded the cap".to_string()),
    }
}

fn board_post_cmd(client: &str, board: &str, file: &str, env: Vec<(String, String)>) -> Cmd {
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
        env,
    }
}

/// A private directory (mode 700) created fresh, so the name cannot be a planted one.
fn private_dir() -> std::io::Result<std::path::PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let dir = std::env::temp_dir().join(format!(
        "cort-evals-ci-triage-{}-{nanos}",
        std::process::id()
    ));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    Ok(dir)
}

fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(text.as_bytes())
}

/// One board post. The client reads its key from `$HOME/.secrets`, so it gets a temporary
/// `HOME` made here from `AI_BOARD_KEY` for this one call and removed afterwards; nothing
/// else (ilogpipe included) ever sees that file.
fn post_to_board(opts: &Opts, env: &Env, body: &str, runner: &dyn CmdRunner) -> Result<(), String> {
    let key = env
        .ai_board_key
        .as_deref()
        .filter(|k| !k.contains(['\n', '\r']))
        .ok_or_else(|| "board post: AI_BOARD_KEY is not usable".to_string())?;
    let dir = private_dir().map_err(|_| "board post: no private directory".to_string())?;
    let home = dir.to_string_lossy().into_owned();
    let file = dir.join("post.txt");
    let result = write_private(&dir.join(".secrets"), &format!("AI_BOARD_KEY={key}\n"))
        .and_then(|_| write_private(&file, body))
        .map_err(|_| "board post: could not write the post".to_string())
        .and_then(|_| {
            describe(
                runner.run(board_post_cmd(
                    &opts.board_client,
                    &opts.board,
                    &file.to_string_lossy(),
                    env.board(&home),
                )),
                "board post",
            )
            .map(|_| ())
        });
    let _ = std::fs::remove_dir_all(&dir);
    result
}

// --- options and the subcommand -----------------------------------------------------------------

pub struct Opts {
    pub run_id: u64,
    pub repo: String,
    pub workflow: String,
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
        workflow: DEFAULT_WORKFLOW.to_string(),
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
            "--workflow" => {
                opts.workflow = value_after(argv, i, "--workflow")?;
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

/// What one triage produced: the report value (printed as the one JSON object) and the exit
/// code. The post body, when there is one, is a string field of the report.
struct Outcome {
    report: Value,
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

fn machine() -> Value {
    json!({
        "id": cort::usage::machine_id(),
        "source": cort::usage::machine_id_source(),
    })
}

/// A report that never got as far as a decision: refused (exit 2) or unreadable (exit 1).
fn early_report(
    opts: &Opts,
    decision: &str,
    cause: &str,
    errors: Vec<String>,
    post_body: Option<String>,
    posted: bool,
) -> Value {
    json!({
        "run": opts.run_id,
        "decision": decision,
        "cause": one_line(cause),
        "posted": posted,
        "reran": false,
        "dry_run": opts.dry_run,
        "errors": errors.iter().map(|e| one_line(e)).collect::<Vec<_>>(),
        "post_body": post_body,
        "machine": machine(),
    })
}

/// `gh` could not give the run: say so on the board (unless dry) and exit 1.
fn unreadable(opts: &Opts, env: &Env, runner: &dyn CmdRunner, error: String) -> Outcome {
    let body = build_unreadable_post(&opts.to, &opts.repo, opts.run_id);
    let mut errors = vec![error];
    let mut posted = false;
    if opts.dry_run {
        errors.push("dry run: post not performed".to_string());
    } else {
        match post_to_board(opts, env, &body, runner) {
            Ok(()) => posted = true,
            Err(e) => errors.push(e),
        }
    }
    Outcome {
        report: early_report(
            opts,
            "error",
            "triage could not read the run",
            errors,
            Some(body),
            posted,
        ),
        exit: 1,
    }
}

fn triage(opts: &Opts, env: &Env, runner: &dyn CmdRunner) -> Outcome {
    let mut errors: Vec<String> = Vec::new();

    // Verify the target before anything else reads a log, reruns or posts.
    let meta = match describe(
        runner.run(gh_meta_cmd(opts.run_id, &opts.repo, env)),
        "gh api run",
    )
    .and_then(|raw| parse_run_meta(&raw))
    {
        Ok(meta) => meta,
        Err(e) => return unreadable(opts, env, runner, e),
    };
    if let Err(why) = verify_run(&meta, &opts.repo, &opts.workflow) {
        return Outcome {
            report: early_report(opts, "refused", &why, vec![why.clone()], None, false),
            exit: 2,
        };
    }

    let view = match describe(
        runner.run(gh_view_cmd(
            opts.run_id,
            &opts.repo,
            "attempt,conclusion,headSha,headBranch,url,jobs",
            env,
        )),
        "gh run view --json",
    )
    .and_then(|raw| parse_run_view(&raw))
    {
        Ok(view) => view,
        Err(e) => return unreadable(opts, env, runner, e),
    };

    let (failed, cancelled) = split_conclusions(&view.jobs);
    let mut annotations: HashMap<i64, Vec<Annotation>> = HashMap::new();
    if failed.is_empty() && view.malformed_jobs == 0 && !cancelled.is_empty() {
        // The annotations can only matter when nothing failed and something was cancelled. An
        // unreadable set leaves its job unknown, which reports; the failure is recorded.
        for job in &cancelled {
            let what = format!("annotations for job {}", job.database_id);
            match describe(
                runner.run(gh_annotations_cmd(&opts.repo, job.database_id, env)),
                &what,
            )
            .and_then(|raw| parse_annotations(&raw))
            {
                Ok(anns) => {
                    annotations.insert(job.database_id, anns);
                }
                Err(e) => errors.push(e),
            }
        }
    }

    let reading = read_jobs(&view.jobs, view.malformed_jobs, &annotations);
    let mut raw_log: Option<String> = None;
    let mut model_input: Option<String> = None;
    let model = match reading {
        JobsReading::Failed => {
            match describe(
                runner.run(gh_log_cmd(opts.run_id, &opts.repo, env)),
                "gh run view --log-failed",
            ) {
                Ok(raw) => {
                    let text = String::from_utf8_lossy(&raw).into_owned();
                    let summary = build_summary(view.attempt, &view.jobs, &count_log(&text));
                    raw_log = Some(text);
                    let asked = ask_ilogpipe(&opts.ilogpipe, &summary, runner, env);
                    model_input = Some(summary);
                    Some(asked)
                }
                Err(e) => Some(ModelInput::Skipped(format!("failed log unavailable: {e}"))),
            }
        }
        _ => None,
    };
    let decision = decide(&reading, view.attempt, model.as_ref());

    let lines = failing_lines(raw_log.as_deref().unwrap_or(""));
    let cancelled_names: Vec<String> = cancelled.iter().map(|j| j.name.clone()).collect();
    let post_for = |kind: PostKind, headline: &str| {
        build_post(&PostInput {
            kind,
            to: &opts.to,
            branch: &view.head_branch,
            sha: &view.head_sha,
            headline,
            failed: &failed,
            cancelled: &cancelled_names,
            failing_lines: &lines,
            url: &view.url,
        })
    };

    let (mut reran, mut posted) = (false, false);
    let mut action_failed = false;
    let mut attempt_moved = false;
    let mut post_body: Option<String> = None;
    match decision.action {
        Action::Rerun => {
            if decision.note {
                post_body = Some(post_for(PostKind::Rerun, &decision.headline));
            }
            if opts.dry_run {
                errors.push("dry run: rerun not performed".to_string());
            } else {
                // Someone else may have reran the run since it was read: re-read the attempt
                // immediately before acting, and do nothing if it moved.
                let again = describe(
                    runner.run(gh_view_cmd(opts.run_id, &opts.repo, "attempt", env)),
                    "gh run view attempt",
                )
                .map(|raw| parse_attempt(&raw));
                match again {
                    Ok(Some(now)) if Some(now) == view.attempt => {
                        match describe(
                            runner.run(gh_rerun_cmd(opts.run_id, &opts.repo, env)),
                            "gh run rerun --failed",
                        ) {
                            Ok(_) => {
                                reran = true;
                                if let Some(body) = &post_body {
                                    match post_to_board(opts, env, body, runner) {
                                        Ok(()) => posted = true,
                                        Err(e) => {
                                            errors.push(e);
                                            action_failed = true;
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                errors.push(e);
                                action_failed = true;
                                // Report with that fact instead of leaving the red run unseen.
                                let body = post_for(
                                    PostKind::Red,
                                    &format!("rerun failed after {}", decision.cause),
                                );
                                match post_to_board(opts, env, &body, runner) {
                                    Ok(()) => posted = true,
                                    Err(e) => errors.push(e),
                                }
                                post_body = Some(body);
                            }
                        }
                    }
                    Ok(Some(now)) => {
                        // Two valid, different numbers: the only "moved".
                        attempt_moved = true;
                        errors.push(format!(
                            "attempt moved from {} to {}: someone else reran the run, not rerunning",
                            view.attempt.map_or("?".to_string(), |a| a.to_string()),
                            now,
                        ));
                        post_body = None;
                    }
                    unreadable => {
                        // A failed read, or one that carries no valid attempt: not "moved".
                        // No rerun; report it so the red run is still seen, and exit 1.
                        errors.push(match unreadable {
                            Err(e) => e,
                            _ => "gh run view attempt: no valid attempt in the answer".to_string(),
                        });
                        action_failed = true;
                        let body = post_for(
                            PostKind::Red,
                            &format!(
                                "attempt could not be re-read, not rerunning: {}",
                                decision.cause
                            ),
                        );
                        match post_to_board(opts, env, &body, runner) {
                            Ok(()) => posted = true,
                            Err(e) => errors.push(e),
                        }
                        post_body = Some(body);
                    }
                }
            }
        }
        Action::Report => {
            let body = post_for(PostKind::Red, &decision.headline);
            if opts.dry_run {
                errors.push("dry run: post not performed".to_string());
            } else {
                match post_to_board(opts, env, &body, runner) {
                    Ok(()) => posted = true,
                    Err(e) => {
                        errors.push(e);
                        action_failed = true;
                    }
                }
            }
            post_body = Some(body);
        }
        Action::Ignore => {}
    }

    let (verdict, confidence) = match &model {
        Some(ModelInput::Answer(a)) => (json!(a.verdict), json!(a.confidence)),
        _ => (Value::Null, Value::Null),
    };
    let report = json!({
        "run": opts.run_id,
        "url": one_line(&view.url),
        "attempt": view.attempt,
        "decision": decision.action.name(),
        "cause": one_line(&decision.cause),
        "verdict": verdict,
        "confidence": confidence,
        "posted": posted,
        "reran": reran,
        "attempt_moved": attempt_moved,
        "dry_run": opts.dry_run,
        "errors": errors.iter().map(|e| one_line(e)).collect::<Vec<_>>(),
        "post_body": post_body,
        "model_input": model_input,
        "machine": machine(),
    });
    Outcome {
        report,
        exit: i32::from(action_failed),
    }
}

fn step_summary(report: &Value) -> String {
    let text = |key: &str| one_line(report[key].as_str().unwrap_or_default());
    let mut out = String::from("## CI triage\n\n");
    out.push_str(&format!(
        "- run: {} (attempt {})\n",
        text("url"),
        report["attempt"]
    ));
    out.push_str(&format!(
        "- decision: {} — {}\n",
        text("decision"),
        text("cause")
    ));
    out.push_str(&format!(
        "- reran: {}, posted: {}\n",
        report["reran"], report["posted"]
    ));
    if let Some(verdict) = report["verdict"].as_str() {
        out.push_str(&format!(
            "- ilogpipe: {} (confidence {})\n",
            one_line(verdict),
            report["confidence"]
        ));
    }
    if let Some(errors) = report["errors"].as_array() {
        for e in errors {
            out.push_str(&format!(
                "- {}\n",
                cap_bytes(&one_line(e.as_str().unwrap_or_default()), POST_LINE_CAP)
            ));
        }
    }
    out
}

/// The subcommand against the process environment: see [`run_with_env`].
pub fn run(argv: &[String], runner: &dyn CmdRunner) -> i32 {
    run_with_env(argv, runner, &Env::from_process())
}

/// Parse, triage through `runner`, print the one JSON object (the post body is its
/// `post_body` string field), append the step summary when GitHub asks for one, and return the
/// exit code (0 carried out / dry run / ignore, 1 a needed rerun or post failed or the run
/// could not be read, 2 usage or a run that is not triageable).
pub fn run_with_env(argv: &[String], runner: &dyn CmdRunner, env: &Env) -> i32 {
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
    let outcome = triage(&opts, env, runner);
    println!(
        "{}",
        serde_json::to_string_pretty(&outcome.report).unwrap_or_default()
    );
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

    /// What a board post looked like at the moment the client was started: the body file and
    /// the private `HOME` (the temporary directory is gone by the time a test asserts).
    #[derive(Debug, Clone)]
    struct PostRecord {
        body: String,
        home: String,
        secrets: String,
        secrets_mode: Option<u32>,
    }

    /// Scripted outcomes, popped in call order (the subcommand's call order is deterministic),
    /// with every call recorded so tests can assert on the exact commands, stdin and env.
    struct FakeRunner {
        outcomes: Mutex<VecDeque<CmdResult>>,
        calls: Mutex<Vec<Cmd>>,
        posts: Mutex<Vec<PostRecord>>,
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

        fn posts(&self) -> Vec<PostRecord> {
            self.posts.lock().unwrap().clone()
        }
    }

    fn env_value(cmd: &Cmd, key: &str) -> Option<String> {
        cmd.env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }

    impl CmdRunner for FakeRunner {
        fn run(&self, cmd: Cmd) -> CmdResult {
            // A board post is recognized by its verb, so the fake can keep what the client
            // would have seen before the real caller removes the temporary directory.
            if cmd.args.first().map(String::as_str) == Some("board") {
                let file = cmd
                    .args
                    .iter()
                    .position(|a| a == "--file")
                    .and_then(|i| cmd.args.get(i + 1))
                    .cloned()
                    .unwrap_or_default();
                let home = env_value(&cmd, "HOME").unwrap_or_default();
                let secrets_path = std::path::Path::new(&home).join(".secrets");
                #[cfg(unix)]
                let secrets_mode = {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::metadata(&secrets_path)
                        .ok()
                        .map(|m| m.permissions().mode() & 0o777)
                };
                #[cfg(not(unix))]
                let secrets_mode = None;
                self.posts.lock().unwrap().push(PostRecord {
                    body: std::fs::read_to_string(&file).unwrap_or_default(),
                    home: home.clone(),
                    secrets: std::fs::read_to_string(&secrets_path).unwrap_or_default(),
                    secrets_mode,
                });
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
            failed_steps: Vec::new(),
        }
    }

    /// Placeholder values, never real ones: each is distinct so a test can tell which child
    /// received which.
    fn test_env() -> Env {
        Env {
            path: Some("pathval".to_string()),
            home: Some("homeval".to_string()),
            gh_token: Some("ghtokenval".to_string()),
            openrouter_api_key: Some("openrouterval".to_string()),
            m4m_table: Some("m4mtableval".to_string()),
            ai_board_key: Some("boardkeyval".to_string()),
        }
    }

    fn run_view_json(jobs: &str, attempt: u64) -> String {
        format!(
            r#"{{"attempt":{attempt},"conclusion":"failure","headSha":"517e3609deadbeefcafe","headBranch":"master","url":"https://example/acts/runs/42","jobs":[{jobs}]}}"#
        )
    }

    fn meta_json(path: &str, event: &str, status: &str, conclusion: &str, repo: &str) -> String {
        format!(
            r#"{{"path":"{path}","event":"{event}","status":"{status}","conclusion":"{conclusion}","head_repository":{{"full_name":"{repo}"}}}}"#
        )
    }

    fn meta_ok() -> String {
        meta_json(
            ".github/workflows/ci.yml",
            "push",
            "completed",
            "failure",
            "o/r",
        )
    }

    const MACOS_JOB: &str =
        r#"{"databaseId":101,"name":"cort (macos-latest)","conclusion":"cancelled"}"#;

    /// The two annotations every one of the 14 measured cancelled macOS jobs carried.
    const REAL_ANNOTATIONS: &str = r#"[{"annotation_level":"failure","title":"","message":"The job was not acquired by Runner of type hosted even after multiple attempts"},{"annotation_level":"notice","title":"","message":"Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times."}]"#;

    fn anns(messages: &[&str]) -> Vec<Annotation> {
        messages
            .iter()
            .map(|m| Annotation {
                message: m.to_string(),
            })
            .collect()
    }

    fn real_anns() -> Vec<Annotation> {
        parse_annotations(REAL_ANNOTATIONS.as_bytes()).unwrap()
    }

    fn retryable() -> ModelInput {
        ModelInput::Answer(ModelAnswer {
            verdict: "RETRYABLE".to_string(),
            confidence: 0.7656,
            reason: String::new(),
        })
    }

    fn is_failure_line(line: &str) -> bool {
        failure_kind(line).is_some()
    }

    // -- decide -----------------------------------------------------------------------------------

    #[test]
    fn runner_unavailable_reruns_without_asking_a_model() {
        let d = decide(&JobsReading::RunnerUnavailable, Some(1), None);
        assert_eq!(d.action, Action::Rerun);
        assert_eq!(d.cause, "runner unavailable");
        assert!(!d.note, "a runner-unavailable rerun is not a model verdict");
    }

    #[test]
    fn a_runner_unavailable_rerun_keeps_attempts_one_and_two_only() {
        for attempt in [1u64, 2] {
            let d = decide(&JobsReading::RunnerUnavailable, Some(attempt), None);
            assert_eq!(d.action, Action::Rerun, "attempt {attempt}");
        }
        for attempt in [3u64, 4] {
            let d = decide(&JobsReading::RunnerUnavailable, Some(attempt), None);
            assert_eq!(d.action, Action::Report, "attempt {attempt}");
            assert!(d.cause.contains("runner unavailable"), "{}", d.cause);
            assert!(
                d.cause.contains(&format!("attempt {attempt}")),
                "{}",
                d.cause
            );
        }
    }

    #[test]
    fn a_model_verdict_reruns_on_attempt_one_only_and_notes_the_board() {
        let d = decide(&JobsReading::Failed, Some(1), Some(&retryable()));
        assert_eq!(d.action, Action::Rerun);
        assert_eq!(d.cause, "ilogpipe: RETRYABLE");
        assert!(d.note, "a model-driven rerun posts a note");
        for attempt in [2u64, 3] {
            let d = decide(&JobsReading::Failed, Some(attempt), Some(&retryable()));
            assert_eq!(d.action, Action::Report, "attempt {attempt}");
            assert!(d.cause.contains("ilogpipe: RETRYABLE"), "{}", d.cause);
            assert!(
                d.cause.contains(&format!("attempt {attempt}")),
                "{}",
                d.cause
            );
        }
    }

    #[test]
    fn an_unreadable_attempt_never_reruns() {
        for (reading, model) in [
            (JobsReading::RunnerUnavailable, None),
            (JobsReading::Failed, Some(retryable())),
        ] {
            let d = decide(&reading, None, model.as_ref());
            assert_eq!(d.action, Action::Report, "{reading:?}");
            assert!(d.cause.contains("attempt unreadable"), "{}", d.cause);
        }
    }

    #[test]
    fn a_deliberate_cancel_is_the_only_thing_ignored() {
        assert_eq!(
            decide(&JobsReading::Deliberate, Some(1), None).action,
            Action::Ignore
        );
        let d = decide(&JobsReading::CancelledUnknown, Some(1), None);
        assert_eq!(d.action, Action::Report);
        assert_eq!(d.cause, "cancelled, cause unknown");
        let d = decide(
            &JobsReading::Undetermined("no jobs in the run"),
            Some(1),
            None,
        );
        assert_eq!(d.action, Action::Report);
        assert!(d.cause.starts_with("run state undetermined"), "{}", d.cause);
        assert_eq!(d.headline, "run state undetermined");
    }

    #[test]
    fn every_other_verdict_reports_with_the_verdict_as_headline() {
        for verdict in ["OK", "ATTENTION", "BLOCK"] {
            let model = ModelInput::Answer(ModelAnswer {
                verdict: verdict.to_string(),
                confidence: 0.5,
                reason: String::new(),
            });
            let d = decide(&JobsReading::Failed, Some(1), Some(&model));
            assert_eq!(d.action, Action::Report, "{verdict}");
            assert_eq!(d.headline, verdict);
            assert!(d.cause.contains(verdict), "{}", d.cause);
        }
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
            let d = decide(&JobsReading::Failed, Some(1), Some(&model));
            assert_eq!(d.action, Action::Report, "{model:?}");
            assert!(!d.cause.is_empty());
        }
        let d = decide(&JobsReading::Failed, Some(1), None);
        assert_eq!(d.action, Action::Report);
        assert_eq!(d.cause, "ilogpipe unavailable");
    }

    // -- read_jobs --------------------------------------------------------------------------------

    fn map_of(entries: Vec<(i64, Vec<Annotation>)>) -> HashMap<i64, Vec<Annotation>> {
        entries.into_iter().collect()
    }

    #[test]
    fn the_measured_annotations_read_as_runner_unavailable() {
        // Real shape: a failure annotation plus a notice; the notice must not matter.
        let jobs = vec![
            job(1, "cort (macos-latest)", "cancelled"),
            job(2, "cort-evals (macos-latest)", "cancelled"),
            job(3, "cort (ubuntu-latest)", "success"),
        ];
        let map = map_of(vec![(1, real_anns()), (2, real_anns())]);
        assert_eq!(real_anns().len(), 2);
        assert_eq!(read_jobs(&jobs, 0, &map), JobsReading::RunnerUnavailable);
    }

    #[test]
    fn one_matching_annotation_is_enough_and_the_wording_is_case_insensitive() {
        assert!(says_runner_unavailable(
            "THE JOB WAS NOT ACQUIRED BY RUNNER of type hosted"
        ));
        assert!(says_runner_unavailable("not acquired by a runner"));
        // Both words are required.
        assert!(!says_runner_unavailable("not acquired by anyone"));
        assert!(!says_runner_unavailable("a runner was busy"));
    }

    #[test]
    fn a_person_or_concurrency_cancel_is_the_only_deliberate_reading() {
        for wording in [
            "Canceling since a higher priority waiting request for 'ci-refs/heads/master' exists",
            "The run was canceled by @someone.",
        ] {
            let jobs = vec![job(1, "cort (macos-latest)", "cancelled")];
            let map = map_of(vec![(1, anns(&[wording]))]);
            assert_eq!(
                read_jobs(&jobs, 0, &map),
                JobsReading::Deliberate,
                "wording {wording}"
            );
        }
    }

    /// The three annotations of the cancelled job of claudecat run 49475703249 (a real
    /// concurrency cancel): two failures and the macOS capacity notice.
    const REAL_CONCURRENCY_ANNOTATIONS: &str = r#"[{"annotation_level":"failure","title":"","message":"Canceling since a higher priority waiting request for CI-refs/heads/main exists"},{"annotation_level":"failure","title":"","message":"Process completed with exit code 1."},{"annotation_level":"notice","title":"","message":"Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times."}]"#;

    #[test]
    fn a_real_concurrency_cancel_is_deliberate() {
        let jobs = vec![job(1, "cort (macos-latest)", "cancelled")];
        let map = map_of(vec![(
            1,
            parse_annotations(REAL_CONCURRENCY_ANNOTATIONS.as_bytes()).unwrap(),
        )]);
        assert_eq!(read_jobs(&jobs, 0, &map), JobsReading::Deliberate);
    }

    #[test]
    fn unknown_wording_no_annotations_or_unreadable_ones_are_reported_not_ignored() {
        let jobs = vec![job(1, "cort (macos-latest)", "cancelled")];
        let unknown = map_of(vec![(1, anns(&["The operation was canceled."]))]);
        assert_eq!(read_jobs(&jobs, 0, &unknown), JobsReading::CancelledUnknown);
        let none = map_of(vec![(1, Vec::new())]);
        assert_eq!(read_jobs(&jobs, 0, &none), JobsReading::CancelledUnknown);
        // Absent from the map: the annotations could not be read.
        assert_eq!(
            read_jobs(&jobs, 0, &HashMap::new()),
            JobsReading::CancelledUnknown
        );
    }

    #[test]
    fn a_mix_of_causes_among_cancelled_jobs_is_unknown() {
        let jobs = vec![
            job(1, "a", "cancelled"),
            job(2, "b", "cancelled"),
            job(3, "c", "success"),
        ];
        let runner_and_unknown = map_of(vec![
            (1, real_anns()),
            (2, anns(&["something nobody has seen"])),
        ]);
        assert_eq!(
            read_jobs(&jobs, 0, &runner_and_unknown),
            JobsReading::CancelledUnknown
        );
        let runner_and_person = map_of(vec![
            (1, real_anns()),
            (
                2,
                anns(&["Canceling since a higher priority waiting request exists"]),
            ),
        ]);
        assert_eq!(
            read_jobs(&jobs, 0, &runner_and_person),
            JobsReading::CancelledUnknown
        );
    }

    #[test]
    fn a_failed_job_decides_failed_even_with_cancelled_jobs_beside_it() {
        let jobs = vec![
            job(1, "cort (macos-latest)", "cancelled"),
            job(2, "cort (ubuntu-latest)", "failure"),
        ];
        let map = map_of(vec![(1, real_anns())]);
        assert_eq!(read_jobs(&jobs, 0, &map), JobsReading::Failed);
        for conclusion in ["timed_out", "startup_failure"] {
            let jobs = vec![job(1, "x", "success"), job(2, "y", conclusion)];
            assert_eq!(read_jobs(&jobs, 0, &HashMap::new()), JobsReading::Failed);
        }
    }

    #[test]
    fn missing_or_malformed_data_is_undetermined_never_dropped() {
        let undetermined = |r: JobsReading| matches!(r, JobsReading::Undetermined(_));
        // No jobs at all.
        assert!(undetermined(read_jobs(&[], 0, &HashMap::new())));
        // A job without id/name/conclusion (counted by the parser).
        assert!(undetermined(read_jobs(
            &[job(1, "x", "success")],
            1,
            &HashMap::new()
        )));
        // An unknown conclusion, including the empty one.
        for c in ["neutral", "action_required", "stale", ""] {
            assert!(
                undetermined(read_jobs(&[job(1, "x", c)], 0, &HashMap::new())),
                "{c}"
            );
        }
        // A red run the jobs do not explain.
        assert!(undetermined(read_jobs(
            &[job(1, "x", "success"), job(2, "y", "skipped")],
            0,
            &HashMap::new()
        )));
    }

    #[test]
    fn the_run_conclusion_is_never_consulted() {
        // The measured shape: run-level `failure`, macOS jobs cancelled with the real
        // annotations, everything else success. `read_jobs` does not even take the conclusion.
        let jobs = vec![
            job(1, "cort (macos-latest)", "cancelled"),
            job(2, "cort (ubuntu-latest)", "success"),
        ];
        let map = map_of(vec![(1, real_anns())]);
        assert_eq!(read_jobs(&jobs, 0, &map), JobsReading::RunnerUnavailable);
    }

    // -- verify_run -------------------------------------------------------------------------------

    fn meta(path: &str, event: &str, status: &str, conclusion: &str, repo: &str) -> RunMeta {
        parse_run_meta(meta_json(path, event, status, conclusion, repo).as_bytes()).unwrap()
    }

    #[test]
    fn a_failed_push_run_of_the_workflow_and_repo_is_triageable() {
        let m = meta(DEFAULT_WORKFLOW, "push", "completed", "failure", "O/R");
        assert!(verify_run(&m, "o/r", DEFAULT_WORKFLOW).is_ok());
        // `cancelled` is red too, and a workflow_run payload may carry `@ref` after the path.
        let m = meta(
            ".github/workflows/ci.yml@refs/heads/master",
            "push",
            "completed",
            "cancelled",
            "o/r",
        );
        assert!(verify_run(&m, "o/r", DEFAULT_WORKFLOW).is_ok());
    }

    #[test]
    fn every_other_run_is_refused() {
        for (m, why) in [
            (
                meta(
                    ".github/workflows/other.yml",
                    "push",
                    "completed",
                    "failure",
                    "o/r",
                ),
                "workflow",
            ),
            (
                meta(
                    DEFAULT_WORKFLOW,
                    "pull_request",
                    "completed",
                    "failure",
                    "o/r",
                ),
                "event",
            ),
            (
                meta(DEFAULT_WORKFLOW, "push", "completed", "failure", "fork/r"),
                "head repository",
            ),
            (
                meta(DEFAULT_WORKFLOW, "push", "in_progress", "", "o/r"),
                "completed",
            ),
            (
                meta(DEFAULT_WORKFLOW, "push", "completed", "success", "o/r"),
                "did not fail",
            ),
            (
                meta(DEFAULT_WORKFLOW, "push", "completed", "skipped", "o/r"),
                "did not fail",
            ),
            (RunMeta::default(), "workflow"),
        ] {
            let err = verify_run(&m, "o/r", DEFAULT_WORKFLOW).expect_err(why);
            assert!(err.contains(why), "{err}");
        }
        // The expected workflow may be passed in.
        let m = meta(
            ".github/workflows/other.yml",
            "push",
            "completed",
            "failure",
            "o/r",
        );
        assert!(verify_run(&m, "o/r", ".github/workflows/other.yml").is_ok());
    }

    // -- parsing ----------------------------------------------------------------------------------

    #[test]
    fn jobs_without_id_name_or_conclusion_are_counted_not_dropped() {
        let view = parse_run_view(
            run_view_json(
                r#"{"databaseId":1,"name":"a","conclusion":"success"},{"name":"b","conclusion":"success"},{"databaseId":3,"conclusion":"success"},{"databaseId":4,"name":"d","conclusion":""},{"databaseId":5,"name":"e","conclusion":null}"#,
                1,
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(view.jobs.len(), 1);
        assert_eq!(view.malformed_jobs, 4);
    }

    #[test]
    fn the_attempt_must_be_a_positive_integer() {
        for (raw, want) in [
            (r#"{"attempt":2,"jobs":[]}"#, Some(2)),
            (r#"{"attempt":0,"jobs":[]}"#, None),
            (r#"{"jobs":[]}"#, None),
            (r#"{"attempt":"2","jobs":[]}"#, None),
            (r#"{"attempt":-1,"jobs":[]}"#, None),
            (r#"{"attempt":1.5,"jobs":[]}"#, None),
        ] {
            assert_eq!(
                parse_run_view(raw.as_bytes()).unwrap().attempt,
                want,
                "{raw}"
            );
            assert_eq!(parse_attempt(raw.as_bytes()), want, "{raw}");
        }
        assert!(parse_run_view(b"not json").is_err());
    }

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

    // -- one-line text ----------------------------------------------------------------------------

    #[test]
    fn free_text_becomes_one_inert_line() {
        let s = one_line("a\nb\r\nc\td\u{2028}e\u{2029}f\u{85}g\x1b[31mh");
        assert!(
            !s.contains(['\n', '\r', '\t', '\u{2028}', '\u{2029}', '\u{85}', '\x1b']),
            "{s:?}"
        );
        assert!(s.starts_with("a b  c d e f g"), "{s:?}");
        // A mention gets a zero-width space after the @; an @ before a non-word stays.
        assert_eq!(one_line("ping @everyone"), "ping @\u{200b}everyone");
        assert_eq!(
            one_line("a@b and @_x and @ y"),
            "a@\u{200b}b and @\u{200b}_x and @ y"
        );
        // Backticks are the excerpt's business: replaced inside backticks.
        assert_eq!(excerpt("a`b\nc @d"), "`a'b c @\u{200b}d`");
    }

    // -- log cleaning and the post's lines ---------------------------------------------------------

    // -- the real `gh run view --log-failed` shape (real-macos-fail.log, run of 2026-12-16) --------

    /// `job<TAB>step<TAB>timestamp<SPACE>message`, exactly as `gh` prints it: two tabs, then the
    /// timestamp, then ONE space. The earlier fixtures put a third tab there and so never met
    /// the real prefix.
    fn gh_line(ts: &str, msg: &str) -> String {
        format!("cort (macos-latest)\tUNKNOWN STEP\t{ts} {msg}")
    }

    /// Lines copied verbatim (timestamps and messages) from the real failed macOS log.
    fn real_log() -> String {
        let first = "cort (macos-latest)\tUNKNOWN STEP\t\u{feff}2026-12-16T02:03:23.1237660Z Current runner version: '2.338.2'".to_string();
        let rows = [
            ("2026-12-16T02:07:23.9838920Z", "test measure_store::tests::commit_failure_rolls_back_and_returns_the_commit_error ... ok"),
            ("2026-12-16T02:07:24.2112690Z", "test memory_store::tests::execute_provisioned_does_not_provision_for_other_errors ... ok"),
            ("2026-12-16T02:09:08.5021410Z", "test a_bare_directory_tmux_session_with_a_null_window_and_tilde_dir_auto_reads_the_full_brief ... FAILED"),
            ("2026-12-16T02:09:08.5492710Z", "test a_bare_directory_hook_conflict_stays_silent_and_writes_nothing ... FAILED"),
            ("2026-12-16T02:09:17.2366640Z", "failures:"),
            ("2026-12-16T02:09:17.2369660Z", "thread 'a_bare_directory_tmux_session_with_a_null_window_and_tilde_dir_auto_reads_the_full_brief' (84965) panicked at tests/wake.rs:1191:10:"),
            ("2026-12-16T02:09:17.2371460Z", "called `Result::unwrap()` on an `Err` value: Os { code: 2, kind: NotFound, message: \"No such file or directory\" }"),
            ("2026-12-16T02:09:17.2375560Z", "thread 'a_bare_directory_hook_conflict_stays_silent_and_writes_nothing' (84963) panicked at tests/wake.rs:1282:10:"),
            ("2026-12-16T02:09:17.2379490Z", "test result: FAILED. 76 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 8.82s"),
            ("2026-12-16T02:09:17.2445880Z", "error: test failed, to rerun pass `--test wake`"),
            ("2026-12-16T02:09:17.2577220Z", "##[error]Process completed with exit code 101."),
        ];
        let mut out = vec![first];
        out.extend(rows.iter().map(|(ts, msg)| gh_line(ts, msg)));
        out.join("\n") + "\n"
    }

    #[test]
    fn a_passing_test_whose_name_says_error_is_never_a_failure_line() {
        for line in [
            "test measure_store::tests::commit_failure_rolls_back_and_returns_the_commit_error ... ok",
            "test a::b::returns_the_error ... ignored",
            "test a::b::panicked_handler_is_quiet ... ok",
        ] {
            assert!(!is_failure_line(line), "{line}");
        }
        for line in [
            "test a_writer_blocked_by_the_lock_gives_up_without_touching_the_file ... FAILED",
            "thread 'a_writer_blocked_by_the_lock_gives_up_without_touching_the_file' (21298) panicked at tests/afk.rs:1581:63:",
            "error: test failed, to rerun pass `--test afk`",
            "error[E0308]: mismatched types",
            "##[error]Process completed with exit code 101.",
        ] {
            assert!(is_failure_line(line), "{line}");
        }
        // `error` in the middle of a message is not a generic error line.
        assert!(!is_failure_line("0 errors, 3 warnings; no error here"));
        assert!(!is_failure_line("running 42 tests"));
        assert!(!is_failure_line("Compiling cort v0.1.0"));
    }

    #[test]
    fn the_post_lines_name_the_failing_tests_once_and_never_a_passing_one() {
        let lines = failing_lines(&real_log());
        assert_eq!(
            lines[0],
            "test a_bare_directory_tmux_session_with_a_null_window_and_tilde_dir_auto_reads_the_full_brief ... FAILED"
        );
        assert_eq!(
            lines[1],
            "test a_bare_directory_hook_conflict_stays_silent_and_writes_nothing ... FAILED"
        );
        // The two panic lines repeat those tests: no line of the five is spent on them.
        assert!(!lines.iter().any(|l| l.contains("panicked")), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.starts_with("error: test failed")),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l.ends_with("... ok")), "{lines:?}");
        assert!(lines.len() <= POST_MAX_LINES);
    }

    #[test]
    fn a_panic_of_a_test_with_no_failed_line_is_still_named_once() {
        let log = [
            gh_line(
                "2026-12-16T02:09:17.2369660Z",
                "thread 'main' (1) panicked at src/x.rs:1:1:",
            ),
            gh_line(
                "2026-12-16T02:09:17.2369661Z",
                "thread 'main' (1) panicked at src/x.rs:1:1:",
            ),
        ]
        .join("\n");
        let lines = failing_lines(&log);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("panicked at"), "{lines:?}");
    }

    #[test]
    fn failing_lines_takes_at_most_five_each_cut_to_200_bytes() {
        let mut trimmed = format!("error: {}", "x".repeat(300));
        for i in 0..7 {
            trimmed.push_str(&format!("\ntest number_{i}_語 ... FAILED"));
        }
        let lines = failing_lines(&trimmed);
        assert_eq!(lines.len(), POST_MAX_LINES);
        for l in &lines {
            assert!(l.len() <= POST_LINE_CAP, "{}", l.len());
        }
        // Test names outrank the generic error even though it came first.
        assert!(lines[0].starts_with("test number_0"), "{lines:?}");
    }

    #[test]
    fn the_real_gh_prefix_ansi_and_the_first_lines_bom_are_stripped() {
        let lines = clean_lines(&real_log());
        assert_eq!(lines[0], "Current runner version: '2.338.2'");
        assert!(lines
            .iter()
            .all(|l| !l.contains("UNKNOWN STEP") && !l.contains("2026-12-16T02")));
        assert!(lines
            .iter()
            .any(|l| l == "error: test failed, to rerun pass `--test wake`"));
        let raw = gh_line(
            "2026-12-17T08:41:29.1234567Z",
            "\x1b[31merror\x1b[0m[E0308]: x",
        );
        assert_eq!(clean_lines(&raw), vec!["error[E0308]: x".to_string()]);
        // Three tabs but no timestamp in field three: not a gh prefix, kept whole.
        assert_eq!(clean_lines("a\tb\tc\t d"), vec!["a\tb\tc\t d".to_string()]);
    }

    // -- the model's input: a summary ---------------------------------------------------------------

    fn steps_job(db: i64, name: &str, conclusion: &str, step: &str) -> String {
        format!(
            r#"{{"databaseId":{db},"name":"{name}","conclusion":"{conclusion}","steps":[{{"name":"Set up job","number":1,"conclusion":"success"}},{{"name":"{step}","number":2,"conclusion":"failure"}},{{"name":"later","number":3,"conclusion":"skipped"}}]}}"#
        )
    }

    #[test]
    fn step_names_map_to_the_fixed_vocabulary_by_the_real_ci_step_names() {
        for (name, want) in [
            (
                "install via installer (pinned ast-grep + cort)",
                StepKind::Installer,
            ),
            ("installer self-check", StepKind::Installer),
            ("install shellcheck (macOS)", StepKind::Installer),
            ("rustfmt", StepKind::Fmt),
            ("clippy (warnings are errors)", StepKind::Clippy),
            ("cargo test", StepKind::Test),
            (
                "release build (needed by smoke tests 14-15)",
                StepKind::ReleaseBuild,
            ),
            ("evals release build", StepKind::ReleaseBuild),
            ("shellcheck", StepKind::Shellcheck),
            ("offline install smoke test", StepKind::Smoke),
            ("ensure rustfmt + clippy", StepKind::Other),
            ("Set up job", StepKind::Other),
            ("bash -n (syntax check)", StepKind::Other),
            ("", StepKind::Other),
        ] {
            assert_eq!(step_kind(name), want, "{name}");
        }
    }

    #[test]
    fn the_failed_step_comes_from_the_steps_json_not_the_log() {
        let view = parse_run_view(
            run_view_json(
                &steps_job(7, "cort (macos-latest)", "failure", "cargo test"),
                1,
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(view.jobs[0].failed_steps, vec![StepKind::Test]);
        // A job without steps still parses; its failed step reads as other in the summary.
        let view = parse_run_view(
            run_view_json(r#"{"databaseId":7,"name":"x","conclusion":"failure"}"#, 1).as_bytes(),
        )
        .unwrap();
        assert!(view.jobs[0].failed_steps.is_empty());
    }

    #[test]
    fn the_summary_has_one_fixed_shape_with_zero_counts_stated() {
        let jobs = vec![
            job(1, "cort (ubuntu-latest)", "success"),
            JobRow {
                failed_steps: vec![StepKind::Test],
                ..job(2, "cort (macos-latest)", "failure")
            },
            JobRow {
                failed_steps: vec![],
                ..job(3, "weird job", "timed_out")
            },
            job(4, "cort-evals (macos-latest)", "cancelled"),
        ];
        let counts = LogCounts {
            lines: 10,
            failed_tests: 2,
            panics: 2,
            ..LogCounts::default()
        };
        let text = build_summary(Some(1), &jobs, &counts);
        assert_eq!(
            text,
            "CI run summary.\n\
Attempt: 1.\n\
Jobs: 1 succeeded, 2 failed, 1 cancelled.\n\
Failed job 1: platform macos, failed step test.\n\
Failed job 2: platform other, failed step other.\n\
Failed log lines examined: 10.\n\
Failed log counts: failed tests 2, panics 2, compile errors 0, lint errors 0, format differences 0, timeouts 0, network errors 0, out of disk 0, killed or out of memory 0, runner lost or shut down 0.\n"
        );
        assert!(build_summary(None, &jobs, &counts).contains("Attempt: unknown."));
    }

    #[test]
    fn the_summary_never_exceeds_its_cap_however_many_jobs_failed() {
        let jobs: Vec<JobRow> = (0..500).map(|i| job(i, "j", "failure")).collect();
        let text = build_summary(Some(1), &jobs, &LogCounts::default());
        assert!(text.len() <= MODEL_INPUT_CAP, "{}", text.len());
        assert!(text.contains("Failed jobs not listed: 492."), "{text}");
    }

    #[test]
    fn the_real_failed_log_counts_by_category() {
        let c = count_log(&real_log());
        assert_eq!(c.lines, 12);
        assert_eq!(c.failed_tests, 2);
        assert_eq!(c.panics, 2);
        assert_eq!(
            LogCounts {
                lines: 0,
                failed_tests: 0,
                panics: 0,
                ..c.clone()
            },
            LogCounts::default(),
            "nothing else was counted: {c:?}"
        );
    }

    #[test]
    fn each_category_counts_only_from_line_forms_that_mean_it() {
        let log = [
            // Passing tests whose names say the words: nothing.
            "test net::network_timeout_is_retried ... ok",
            "test net::connection_refused_maps_to_error ... ok",
            "test disk::no_space_left_on_device_is_reported ... ignored",
            "error[E0308]: mismatched types",
            "error[E0425]: cannot find value",
            "error: could not compile `x` (lib) due to 2 previous errors",
            "= note: `-D warnings` implied by `-D clippy::all`",
            "    = note: `#[deny(dead_code)]` on by default",
            "Diff in src/main.rs:12:",
            "error: operation timed out",
            "##[error]The job exceeded the maximum execution time of 360 minutes.",
            "curl: (28) Operation timed out after 30000 milliseconds",
            "curl: (7) Failed to connect: Connection refused",
            "warning: spurious network error: Connection reset by peer",
            "curl: (6) Could not resolve host: static.crates.io",
            "error: failed to get successful HTTP response: returned error: 503",
            "fatal: unable to access: The requested URL returned error: 429",
            "error: SSL connect error",
            "error: write failed: No space left on device",
            "error: process didn't exit successfully: `rustc` (signal: 9, SIGKILL: kill)",
            "error: memory allocation of 4096 bytes failed",
            "##[error]The runner has received a shutdown signal.",
            "##[error]The hosted runner lost communication with the server.",
            "an ordinary line about timeout settings",
            "returned error: 404",
            // A failing test with such a name: a failed test, nothing else (and the section
            // after its panic is quoted text).
            "test net::connection_reset_timeout ... FAILED",
            "thread 'net::connection_reset_timeout' (1) panicked at src/n.rs:1:1:",
        ]
        .join("\n");
        let c = count_log(&log);
        assert_eq!(c.failed_tests, 1, "{c:?}");
        assert_eq!(c.panics, 1, "{c:?}");
        assert_eq!(c.compile_errors, 2, "{c:?}");
        assert_eq!(c.lint_errors, 2, "{c:?}");
        assert_eq!(c.format_diffs, 1, "{c:?}");
        assert_eq!(c.timeouts, 3, "{c:?}");
        assert_eq!(c.network_errors, 6, "{c:?}");
        assert_eq!(c.out_of_disk, 1, "{c:?}");
        assert_eq!(c.killed, 2, "{c:?}");
        assert_eq!(c.runner_lost, 2, "{c:?}");
    }

    #[test]
    fn the_same_test_failing_on_two_platforms_counts_twice() {
        let log = [
            "test wake::a_writer_gives_up ... FAILED",
            "thread 'wake::a_writer_gives_up' (1) panicked at tests/w.rs:1:1:",
            "test wake::a_writer_gives_up ... FAILED",
            "thread 'wake::a_writer_gives_up' (2) panicked at tests/w.rs:1:1:",
        ]
        .join("\n");
        let c = count_log(&log);
        assert_eq!((c.failed_tests, c.panics), (2, 2), "{c:?}");
        // Only the post deduplicates names.
        assert_eq!(failing_lines(&log).len(), 1, "one name, once");
    }

    #[test]
    fn infrastructure_words_inside_other_text_count_as_nothing() {
        let log = [
            // A rustfmt diff whose content says it.
            "Diff in src/net.rs:12:",
            " let msg = \"Connection refused\";",
            "-    let e = \"out of memory\";",
            "+    let e = \"timed out\";",
            // A compiler source excerpt.
            "error[E0308]: mismatched types",
            "   --> src/net.rs:12:5",
            "12 |     let m = \"Connection refused\";",
            // A failures section: header, panic, assertion text, left/right, captured output.
            "---- net::t stdout ----",
            "thread 'net::t' (1) panicked at src/n.rs:1:1:",
            "assertion failed: out of memory",
            "  left: \"Connection refused\"",
            " right: \"No space left on device\"",
            "error: Connection refused (captured output of the test)",
            "curl: (7) Failed to connect: Connection refused",
            "failures:",
            "    net::t",
            "test result: FAILED. 0 passed; 1 failed",
            // Plain lines that are no tool diagnostic.
            "the build said: connection reset by peer",
            "Killed",
        ]
        .join("\n");
        let c = count_log(&log);
        assert_eq!(
            (
                c.timeouts,
                c.network_errors,
                c.out_of_disk,
                c.killed,
                c.runner_lost
            ),
            (0, 0, 0, 0, 0),
            "{c:?}"
        );
        assert_eq!(
            (c.format_diffs, c.compile_errors, c.panics),
            (1, 1, 1),
            "{c:?}"
        );
    }

    #[test]
    fn a_tools_own_diagnostic_counts_once_with_its_caused_by_lines() {
        let log = [
            "error: failed to download from `https://index.crates.io/x`",
            "",
            "Caused by:",
            "  failed to connect",
            "  Connection refused (os error 111)",
            "curl: (6) Could not resolve host: static.crates.io",
            "warning: spurious network error (2 tries remaining): Connection reset by peer",
            "ssh: connect to host github.com port 22: Connection refused",
            "fatal: unable to access: The requested URL returned error: 503",
            "##[error]No space left on device",
            "##[error]The runner has received a shutdown signal.",
            "error: process didn't exit successfully: `rustc` (signal: 9, SIGKILL: kill)",
            // The same words after the section ended count again as new diagnostics.
            "error: operation timed out",
        ]
        .join("\n");
        let c = count_log(&log);
        assert_eq!(c.network_errors, 5, "{c:?}");
        assert_eq!(c.out_of_disk, 1, "{c:?}");
        assert_eq!(c.runner_lost, 1, "{c:?}");
        assert_eq!(c.killed, 1, "{c:?}");
        assert_eq!(c.timeouts, 1, "{c:?}");
    }

    #[test]
    fn the_summary_for_the_real_log_is_what_ilogpipe_reads() {
        let jobs = vec![JobRow {
            failed_steps: vec![StepKind::Test],
            ..job(1, "cort (macos-latest)", "failure")
        }];
        let fake = FakeRunner::new(vec![ok(
            r#"{"verdict":"RETRYABLE","confidence":0.7,"reason":""}"#,
        )]);
        let summary = build_summary(Some(1), &jobs, &count_log(&real_log()));
        let input = ask_ilogpipe("ilogpipe", &summary, &fake, &test_env());
        assert!(matches!(input, ModelInput::Answer(_)));
        let call = &fake.calls()[0];
        assert_eq!(call.args, vec!["--json".to_string()]);
        assert_eq!(
            String::from_utf8(call.stdin.clone().unwrap()).unwrap(),
            summary
        );
    }

    // -- the model call ---------------------------------------------------------------------------

    #[test]
    fn every_ilogpipe_failure_mode_maps_to_a_fixed_failed_input() {
        for (result, want) in [
            (
                CmdResult::Exit(1, "boom with a secret".into()),
                "ilogpipe exited 1",
            ),
            (CmdResult::Timeout, "ilogpipe timed out"),
            (
                CmdResult::Spawn("ilogpipe: not found".into()),
                "ilogpipe not found",
            ),
            (CmdResult::Overflow, "ilogpipe output exceeded the cap"),
            (ok("not json"), "ilogpipe output unreadable"),
        ] {
            let fake = FakeRunner::new(vec![result]);
            let input = ask_ilogpipe("ilogpipe", "some log", &fake, &test_env());
            // Fixed words only: the child's stderr never survives into the input.
            assert_eq!(input, ModelInput::Failed(want.to_string()));
        }
    }

    // -- the post ---------------------------------------------------------------------------------

    fn post_input<'a>(
        kind: PostKind,
        failed: &'a [String],
        cancelled: &'a [String],
        lines: &'a [String],
    ) -> PostInput<'a> {
        PostInput {
            kind,
            to: "cortred,jade",
            branch: "master",
            sha: "517e3609deadbeef",
            headline: "ATTENTION",
            failed,
            cancelled,
            failing_lines: lines,
            url: "https://example/acts/runs/42",
        }
    }

    #[test]
    fn the_post_quotes_to_title_headline_jobs_lines_and_url() {
        let failed = vec!["cort (ubuntu-latest)".to_string()];
        let cancelled = vec!["cort (macos-latest)".to_string()];
        let lines = vec!["error[E0308]: mismatched types".to_string()];
        let body = build_post(&post_input(PostKind::Red, &failed, &cancelled, &lines));
        assert_eq!(body.lines().next().unwrap(), "To: cortred,jade");
        assert!(
            body.contains("cort CI red: master 517e3609, ATTENTION"),
            "{body}"
        );
        assert!(
            body.contains(
                "jobs: `cort (ubuntu-latest)` [failed], `cort (macos-latest)` [cancelled]"
            ),
            "{body}"
        );
        assert!(
            body.contains("- `error[E0308]: mismatched types`"),
            "{body}"
        );
        assert!(
            body.trim_end().ends_with("https://example/acts/runs/42"),
            "{body}"
        );
    }

    #[test]
    fn a_rerun_note_says_the_run_was_rerun_and_by_which_verdict() {
        let failed = vec!["cort (ubuntu-latest)".to_string()];
        let lines = vec!["test a::b ... FAILED".to_string()];
        let mut input = post_input(PostKind::Rerun, &failed, &[], &lines);
        input.headline = "ilogpipe: RETRYABLE";
        let body = build_post(&input);
        assert!(
            body.contains("cort CI rerun: master 517e3609, ilogpipe: RETRYABLE"),
            "{body}"
        );
        assert!(body.contains("was rerun"), "{body}");
        assert!(body.contains("- `test a::b ... FAILED`"), "{body}");
    }

    #[test]
    fn every_posted_field_is_one_inert_line() {
        let failed = vec!["job\nTo: evil `x` @team".to_string()];
        let lines = vec!["test a ... FAILED\u{2028}- injected @everyone `tick`".to_string()];
        let mut input = post_input(PostKind::Red, &failed, &[], &lines);
        input.branch = "feat\nTo: x @bob";
        input.headline = "cause\r\nwith newline";
        input.url = "https://example/\nrun";
        input.to = "cortred\nTo: other";
        let body = build_post(&input);
        // Exactly: To, title, jobs, one line, url.
        assert_eq!(body.lines().count(), 5, "{body}");
        assert!(!body.contains('\u{2028}'), "{body:?}");
        assert!(
            !body.contains("@t") && !body.contains("@b") && !body.contains("@e"),
            "{body:?}"
        );
        assert!(
            body.contains("`job To: evil 'x' @\u{200b}team`"),
            "{body:?}"
        );
        assert!(
            body.contains("`test a ... FAILED - injected @\u{200b}everyone 'tick'`"),
            "{body:?}"
        );
    }

    #[test]
    fn the_unreadable_post_names_the_run_and_nothing_from_gh() {
        let body = build_unreadable_post("cortred", "o/r", 42);
        assert!(body.starts_with("To: cortred\n"), "{body}");
        assert!(body.contains("triage could not read the run"), "{body}");
        assert!(
            body.contains("https://github.com/o/r/actions/runs/42"),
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

    fn base_args() -> Vec<&'static str> {
        vec!["ci-triage", "--run-id", "42", "--repo", "o/r"]
    }

    fn with(extra: &[&'static str]) -> Vec<&'static str> {
        let mut a = base_args();
        a.extend_from_slice(extra);
        a
    }

    /// Run the whole subcommand and also hand back the printed report value.
    fn go(argv: &[&str], fake: &FakeRunner) -> Outcome {
        let opts = parse_opts(&args(argv)).expect("usage");
        triage(&opts, &test_env(), fake)
    }

    fn exit_of(argv: &[&str], fake: &FakeRunner) -> i32 {
        run_with_env(&args(argv), fake, &test_env())
    }

    const REAL_FAILED_LOG_RUN: &str =
        r#"{"databaseId":1,"name":"cort (macos-latest)","conclusion":"failure"}"#;

    fn failed_run(attempt: u64) -> String {
        run_view_json(REAL_FAILED_LOG_RUN, attempt)
    }

    #[test]
    fn a_runner_unavailable_run_reruns_only_the_failed_jobs() {
        let view = run_view_json(
            &format!(
                r#"{MACOS_JOB},{{"databaseId":102,"name":"cort-evals (macos-latest)","conclusion":"cancelled"}},{{"databaseId":103,"name":"cort (ubuntu-latest)","conclusion":"success"}}"#
            ),
            1,
        );
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&view),
            ok(REAL_ANNOTATIONS),
            ok(REAL_ANNOTATIONS),
            ok(r#"{"attempt":1}"#),
            ok("rerun scheduled\n"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 0);
        assert_eq!(out.report["reran"], true);
        assert_eq!(out.report["cause"], "runner unavailable");
        assert_eq!(
            fake.programs(),
            v(&["gh", "gh", "gh", "gh", "gh", "gh"]),
            "run meta, view, two annotation reads, attempt re-read, one rerun"
        );
        assert_eq!(
            fake.args_of("gh")[2],
            v(&["api", "repos/o/r/check-runs/101/annotations"])
        );
        assert_eq!(
            fake.args_of("gh")[5],
            v(&["run", "rerun", "42", "-R", "o/r", "--failed"])
        );
        assert!(fake.posts().is_empty(), "no model, no note");
    }

    #[test]
    fn a_deliberately_cancelled_run_is_ignored_without_any_side_effect() {
        let fake = FakeRunner::new(vec![
            ok(&meta_json(
                DEFAULT_WORKFLOW,
                "push",
                "completed",
                "cancelled",
                "o/r",
            )),
            ok(&run_view_json(MACOS_JOB, 1)),
            ok(
                r#"[{"annotation_level":"failure","title":"","message":"Canceling since a higher priority waiting request for 'ci-refs/heads/master' exists"}]"#,
            ),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 0);
        assert_eq!(out.report["decision"], "ignore");
        assert_eq!(fake.programs(), v(&["gh", "gh", "gh"]));
    }

    #[test]
    fn a_cancelled_run_of_unknown_cause_is_reported_and_exits_zero() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&run_view_json(MACOS_JOB, 1)),
            ok(r#"[{"annotation_level":"notice","title":"","message":"nothing recognisable"}]"#),
            ok("posted"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 0);
        assert_eq!(out.report["decision"], "report");
        assert_eq!(out.report["cause"], "cancelled, cause unknown");
        assert_eq!(out.report["posted"], true);
        let posts = fake.posts();
        assert!(
            posts[0]
                .body
                .contains("cort CI red: master 517e3609, cancelled, cause unknown"),
            "{}",
            posts[0].body
        );
    }

    #[test]
    fn unreadable_annotations_are_reported_and_recorded_not_ignored() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&run_view_json(MACOS_JOB, 1)),
            CmdResult::Timeout,
            ok("posted"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.report["decision"], "report");
        assert_eq!(out.report["cause"], "cancelled, cause unknown");
        let errors = out.report["errors"].to_string();
        assert!(
            errors.contains("annotations for job 101: timed out"),
            "{errors}"
        );
    }

    #[test]
    fn a_run_the_jobs_do_not_explain_is_reported_as_undetermined() {
        for (jobs, _why) in [
            (
                r#"{"databaseId":1,"name":"a","conclusion":"success"}"#,
                "all green",
            ),
            (
                r#"{"databaseId":1,"name":"a","conclusion":"success"},{"name":"b"}"#,
                "malformed job",
            ),
            (
                r#"{"databaseId":1,"name":"a","conclusion":"neutral"}"#,
                "unknown conclusion",
            ),
            ("", "no jobs"),
        ] {
            let fake = FakeRunner::new(vec![
                ok(&meta_ok()),
                ok(&run_view_json(jobs, 1)),
                ok("posted"),
            ]);
            let out = go(&base_args(), &fake);
            assert_eq!(out.exit, 0);
            assert_eq!(out.report["decision"], "report", "{jobs}");
            assert!(
                out.report["cause"]
                    .as_str()
                    .unwrap()
                    .starts_with("run state undetermined"),
                "{}",
                out.report
            );
            assert!(
                fake.posts()[0].body.contains("run state undetermined"),
                "{jobs}"
            );
        }
    }

    #[test]
    fn a_retryable_verdict_reruns_on_attempt_one_and_posts_a_note_with_the_test_names() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&failed_run(1)),
            ok(&real_log()),
            ok(r#"{"verdict":"RETRYABLE","confidence":0.7656,"reason":"net flake"}"#),
            ok(r#"{"attempt":1}"#),
            ok(""),
            ok("posted"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 0);
        assert_eq!(out.report["reran"], true);
        assert_eq!(out.report["posted"], true);
        assert_eq!(out.report["verdict"], "RETRYABLE");
        assert_eq!(
            fake.programs(),
            v(&["gh", "gh", "gh", "ilogpipe", "gh", "gh", "llm4cc"])
        );
        let note = &fake.posts()[0].body;
        assert!(
            note.contains("cort CI rerun: master 517e3609, ilogpipe: RETRYABLE"),
            "{note}"
        );
        assert!(
            note.contains(
                "test a_bare_directory_hook_conflict_stays_silent_and_writes_nothing ... FAILED"
            ),
            "{note}"
        );
    }

    #[test]
    fn a_model_verdict_does_not_rerun_on_attempt_two() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&failed_run(2)),
            ok(&real_log()),
            ok(r#"{"verdict":"RETRYABLE","confidence":0.8,"reason":""}"#),
            ok("posted"),
        ]);
        let out = go(&with(&["--to", "cortred,jade"]), &fake);
        assert_eq!(out.exit, 0);
        assert_eq!(out.report["decision"], "report");
        assert_eq!(out.report["reran"], false);
        let body = &fake.posts()[0].body;
        assert!(body.starts_with("To: cortred,jade\n"), "{body}");
        assert!(
            body.contains("cort CI red: master 517e3609, attempt 2 reached, not rerunning: ilogpipe: RETRYABLE"),
            "{body}"
        );
        assert!(body.contains("`cort (macos-latest)` [failed]"), "{body}");
        assert!(!fake.programs().contains(&"ilogpipe-rerun".to_string()));
        assert!(
            !fake
                .args_of("gh")
                .iter()
                .any(|a| a.first().map(String::as_str) == Some("run")
                    && a.get(1).map(String::as_str) == Some("rerun")),
            "no rerun call"
        );
    }

    #[test]
    fn a_moved_attempt_means_someone_else_reran_and_nothing_is_done() {
        for reread in [ok(r#"{"attempt":2}"#), ok(r#"{"attempt":3}"#)] {
            let fake = FakeRunner::new(vec![
                ok(&meta_ok()),
                ok(&failed_run(1)),
                ok(&real_log()),
                ok(r#"{"verdict":"RETRYABLE","confidence":0.8,"reason":""}"#),
                reread,
            ]);
            let out = go(&base_args(), &fake);
            assert_eq!(out.exit, 0);
            assert_eq!(out.report["reran"], false);
            assert_eq!(out.report["attempt_moved"], true);
            assert!(fake.posts().is_empty(), "nothing posted");
            assert_eq!(fake.programs().len(), 5, "no rerun call");
            assert!(out.report["errors"]
                .to_string()
                .contains("someone else reran"));
        }
    }

    #[test]
    fn an_unreadable_attempt_reread_posts_the_report_and_exits_one_without_rerunning() {
        // A failed read, and reads that succeed but carry no valid attempt: all unreadable,
        // none is "moved".
        for reread in [
            CmdResult::Timeout,
            ok("{}"),
            ok(r#"{"attempt":0}"#),
            ok(r#"{"attempt":"x"}"#),
            ok("not json"),
        ] {
            let fake = FakeRunner::new(vec![
                ok(&meta_ok()),
                ok(&failed_run(1)),
                ok(&real_log()),
                ok(r#"{"verdict":"RETRYABLE","confidence":0.8,"reason":""}"#),
                reread,
                ok("posted"),
            ]);
            let out = go(&base_args(), &fake);
            assert_eq!(out.exit, 1);
            assert_eq!(out.report["reran"], false);
            assert_eq!(out.report["attempt_moved"], false);
            assert_eq!(out.report["posted"], true);
            let body = &fake.posts()[0].body;
            assert!(body.contains("cort CI red:"), "{body}");
            assert!(body.contains("attempt could not be re-read"), "{body}");
            assert!(
                !fake
                    .args_of("gh")
                    .iter()
                    .any(|a| a.get(1).map(String::as_str) == Some("rerun")),
                "no rerun call"
            );
        }
    }

    #[test]
    fn a_runner_cancel_by_the_runner_or_a_bare_by_is_not_a_deliberate_cancel() {
        for wording in [
            "The job was canceled by the runner due to an internal error",
            "The run was canceled by the system.",
            "The run was canceled by @",
            "Canceled by someone",
        ] {
            let jobs = vec![job(1, "cort (macos-latest)", "cancelled")];
            let map = map_of(vec![(1, anns(&[wording]))]);
            assert_eq!(
                read_jobs(&jobs, 0, &map),
                JobsReading::CancelledUnknown,
                "wording {wording}"
            );
        }
    }

    #[test]
    fn a_failed_rerun_posts_the_report_with_that_fact_and_exits_one() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&failed_run(1)),
            ok(&real_log()),
            ok(r#"{"verdict":"RETRYABLE","confidence":0.8,"reason":""}"#),
            ok(r#"{"attempt":1}"#),
            CmdResult::Exit(1, "stderr words that must not leak".into()),
            ok("posted"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 1);
        assert_eq!(out.report["reran"], false);
        assert_eq!(out.report["posted"], true);
        let body = &fake.posts()[0].body;
        assert!(body.contains("cort CI red:"), "{body}");
        assert!(
            body.contains("rerun failed after ilogpipe: RETRYABLE"),
            "{body}"
        );
        let all = format!("{body}{}", out.report);
        assert!(!all.contains("stderr words that must not leak"), "{all}");
    }

    #[test]
    fn a_failed_runner_unavailable_rerun_is_posted_and_exits_one() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&run_view_json(MACOS_JOB, 1)),
            ok(REAL_ANNOTATIONS),
            ok(r#"{"attempt":1}"#),
            CmdResult::Exit(1, "rerun refused".into()),
            ok("posted"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 1);
        assert!(fake.posts()[0]
            .body
            .contains("rerun failed after runner unavailable"));
    }

    #[test]
    fn dry_run_prints_the_body_as_a_json_string_and_does_nothing() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&failed_run(1)),
            ok(&real_log()),
            ok(r#"{"verdict":"ATTENTION","confidence":0.6,"reason":"real bug"}"#),
        ]);
        let out = go(&with(&["--dry-run"]), &fake);
        assert_eq!(out.exit, 0);
        // meta, view, log, ilogpipe — no re-read, no rerun, no board call.
        assert_eq!(fake.programs(), v(&["gh", "gh", "gh", "ilogpipe"]));
        assert!(fake.posts().is_empty());
        let body = out.report["post_body"].as_str().expect("a JSON string");
        assert!(
            body.contains("cort CI red: master 517e3609, ATTENTION"),
            "{body}"
        );
        assert_eq!(out.report["posted"], false);
        assert_eq!(out.report["reran"], false);
        // And the printed form is one JSON object whose body is escaped, not raw lines.
        let printed = serde_json::to_string_pretty(&out.report).unwrap();
        assert!(!printed.contains("\nTo: "), "{printed}");
    }

    #[test]
    fn dry_run_of_a_model_rerun_shows_the_note_and_reruns_nothing() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&failed_run(1)),
            ok(&real_log()),
            ok(r#"{"verdict":"RETRYABLE","confidence":0.7,"reason":""}"#),
        ]);
        let out = go(&with(&["--dry-run"]), &fake);
        assert_eq!(out.exit, 0);
        assert_eq!(fake.programs().len(), 4);
        assert!(out.report["post_body"]
            .as_str()
            .unwrap()
            .contains("cort CI rerun:"));
    }

    #[test]
    fn a_failed_post_exits_one() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&failed_run(1)),
            ok(&real_log()),
            ok(r#"{"verdict":"OK","confidence":0.9,"reason":"real bug"}"#),
            CmdResult::Exit(1, "board unreachable".into()),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 1);
        assert_eq!(
            fake.programs(),
            v(&["gh", "gh", "gh", "ilogpipe", "llm4cc"])
        );
        let post = fake.args_of("llm4cc")[0].clone();
        assert_eq!(post[..3], v(&["board", "post", "claude-code"]));
        assert_eq!(post[3], "--file");
        assert_eq!(post[5..], v(&["--author", "ilogpipe-ci"]));
        assert!(!out.report.to_string().contains("board unreachable"));
    }

    #[test]
    fn a_failed_log_fetch_still_reports_without_asking_the_model() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&failed_run(1)),
            CmdResult::Exit(1, "no log".into()),
            ok("posted"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 0);
        assert_eq!(fake.programs(), v(&["gh", "gh", "gh", "llm4cc"]));
    }

    #[test]
    fn a_run_that_cannot_be_read_posts_that_and_exits_one() {
        // The view fails.
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            CmdResult::Exit(1, "run not found".into()),
            ok("posted"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 1);
        assert_eq!(out.report["posted"], true);
        assert!(fake.posts()[0]
            .body
            .contains("triage could not read the run"));
        // The metadata read fails, or is not JSON.
        for first in [CmdResult::Timeout, ok("<html>")] {
            let fake = FakeRunner::new(vec![first, ok("posted")]);
            let out = go(&base_args(), &fake);
            assert_eq!(out.exit, 1);
            assert_eq!(fake.programs(), v(&["gh", "llm4cc"]));
        }
        // Dry run only prints.
        let fake = FakeRunner::new(vec![CmdResult::Timeout]);
        let out = go(&with(&["--dry-run"]), &fake);
        assert_eq!(out.exit, 1);
        assert!(out.report["post_body"].is_string());
        assert_eq!(fake.programs(), v(&["gh"]));
    }

    #[test]
    fn a_run_that_is_not_triageable_is_refused_with_exit_two_and_nothing_else() {
        for meta in [
            meta_json(
                ".github/workflows/other.yml",
                "push",
                "completed",
                "failure",
                "o/r",
            ),
            meta_json(
                DEFAULT_WORKFLOW,
                "pull_request",
                "completed",
                "failure",
                "o/r",
            ),
            meta_json(DEFAULT_WORKFLOW, "push", "completed", "failure", "fork/r"),
            meta_json(DEFAULT_WORKFLOW, "push", "in_progress", "", "o/r"),
            meta_json(DEFAULT_WORKFLOW, "push", "completed", "success", "o/r"),
        ] {
            let fake = FakeRunner::new(vec![ok(&meta)]);
            assert_eq!(exit_of(&base_args(), &fake), 2, "{meta}");
            assert_eq!(
                fake.programs(),
                v(&["gh"]),
                "only the verification read: {meta}"
            );
        }
        // The expected workflow can be passed in.
        let fake = FakeRunner::new(vec![
            ok(&meta_json(
                ".github/workflows/other.yml",
                "push",
                "completed",
                "failure",
                "o/r",
            )),
            ok(&run_view_json(MACOS_JOB, 1)),
            ok(REAL_ANNOTATIONS),
            ok(r#"{"attempt":1}"#),
            ok(""),
        ]);
        let out = go(&with(&["--workflow", ".github/workflows/other.yml"]), &fake);
        assert_eq!(out.exit, 0);
    }

    // -- what each child is given -----------------------------------------------------------------

    #[test]
    fn each_child_gets_only_its_own_secret() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&failed_run(1)),
            ok(&real_log()),
            ok(r#"{"verdict":"ATTENTION","confidence":0.6,"reason":""}"#),
            ok("posted"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 0);
        let calls = fake.calls();
        let keys = |c: &Cmd| -> Vec<String> {
            let mut k: Vec<String> = c.env.iter().map(|(k, _)| k.clone()).collect();
            k.sort();
            k
        };
        for gh in calls.iter().filter(|c| c.program == "gh") {
            assert_eq!(keys(gh), v(&["GH_TOKEN", "HOME", "PATH"]));
            assert_eq!(env_value(gh, "GH_TOKEN").as_deref(), Some("ghtokenval"));
        }
        let model = calls.iter().find(|c| c.program == "ilogpipe").unwrap();
        assert_eq!(
            keys(model),
            v(&["HOME", "M4M_TABLE", "OPENROUTER_API_KEY", "PATH"])
        );
        let board = calls.iter().find(|c| c.program == "llm4cc").unwrap();
        assert_eq!(keys(board), v(&["HOME", "PATH"]));
        assert!(!board.env.iter().any(|(_, v)| v.contains("boardkeyval")));
        assert!(!model.env.iter().any(|(_, v)| v.contains("boardkeyval")));
    }

    #[test]
    fn the_board_client_gets_a_private_home_with_the_key_that_is_removed_afterwards() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&failed_run(1)),
            ok(&real_log()),
            ok(r#"{"verdict":"ATTENTION","confidence":0.6,"reason":""}"#),
            ok("posted"),
        ]);
        go(&base_args(), &fake);
        let post = &fake.posts()[0];
        assert_ne!(post.home, "homeval", "not the runner's HOME");
        assert!(!post.home.is_empty());
        assert_eq!(post.secrets, "AI_BOARD_KEY=boardkeyval\n");
        #[cfg(unix)]
        assert_eq!(post.secrets_mode, Some(0o600));
        assert!(
            !std::path::Path::new(&post.home).exists(),
            "the private HOME is removed after the post"
        );
        // ilogpipe ran with the runner's HOME, which holds no .secrets written by this tool.
        let model = fake
            .calls()
            .into_iter()
            .find(|c| c.program == "ilogpipe")
            .unwrap();
        assert_eq!(env_value(&model, "HOME").as_deref(), Some("homeval"));
    }

    #[test]
    fn a_missing_board_key_fails_the_post_and_exits_one() {
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(&failed_run(1)),
            ok(&real_log()),
            ok(r#"{"verdict":"ATTENTION","confidence":0.6,"reason":""}"#),
        ]);
        let mut env = test_env();
        env.ai_board_key = None;
        let opts = parse_opts(&args(&base_args())).unwrap();
        let out = triage(&opts, &env, &fake);
        assert_eq!(out.exit, 1);
        assert_eq!(out.report["posted"], false);
        assert_eq!(fake.programs().len(), 4, "the client was never started");
    }

    #[test]
    fn hostile_log_and_branch_text_cannot_break_the_post() {
        let view = r#"{"attempt":1,"conclusion":"failure","headSha":"517e3609deadbeef","headBranch":"x\nTo: evil @everyone","url":"https://example/acts/runs/42","jobs":[{"databaseId":1,"name":"job @team\u2028x","conclusion":"failure"}]}"#;
        let log = gh_line("2026-12-16T02:09:08.5021410Z", "test a ... FAILED");
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(view),
            ok(&log),
            ok(r#"{"verdict":"BLOCK","confidence":0.6,"reason":""}"#),
            ok("posted"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 0);
        let body = &fake.posts()[0].body;
        assert_eq!(
            body.lines().filter(|l| l.starts_with("To:")).count(),
            1,
            "{body}"
        );
        assert!(!body.contains("@e") && !body.contains("@t"), "{body:?}");
    }

    /// Strings that must never reach the model: each is copied from a field GitHub or the log
    /// controls.
    const MARKERS: [&str; 7] = [
        "sk-FAKEKEY123456",
        "/home/secretuser/project/src/lib.rs",
        "@mentionmarker",
        "marker_test_name_xyz",
        "branch-marker-q",
        "job-marker-name",
        "step-marker-name",
    ];

    fn marker_log() -> String {
        [
            "test marker_test_name_xyz ... FAILED",
            "thread 'marker_test_name_xyz' (1) panicked at /home/secretuser/project/src/lib.rs:3:4:",
            "assertion failed: token == \"sk-FAKEKEY123456\" ping @mentionmarker",
            "error: test failed, to rerun pass `--test marker_test_name_xyz`",
            "curl: (7) Failed to connect: Connection refused",
            "error: step-marker-name timed out",
            "test result: FAILED. 0 passed; 1 failed",
        ]
        .iter()
        .map(|m| gh_line("2026-12-16T02:09:17.2369660Z", m))
        .collect::<Vec<_>>()
        .join("\n")
    }

    #[test]
    fn nothing_copied_from_the_log_or_github_reaches_the_model() {
        let view = r#"{"attempt":1,"conclusion":"failure","headSha":"517e3609deadbeef","headBranch":"branch-marker-q","url":"https://example/acts/runs/42","jobs":[{"databaseId":1,"name":"job-marker-name (ubuntu-latest)","conclusion":"failure","steps":[{"name":"step-marker-name","number":1,"conclusion":"failure"}]}]}"#;
        let fake = FakeRunner::new(vec![
            ok(&meta_ok()),
            ok(view),
            ok(&marker_log()),
            ok(r#"{"verdict":"ATTENTION","confidence":0.6,"reason":""}"#),
            ok("posted"),
        ]);
        let out = go(&base_args(), &fake);
        assert_eq!(out.exit, 0);
        let stdin = String::from_utf8(
            fake.calls()
                .iter()
                .find(|c| c.program == "ilogpipe")
                .expect("the model was asked")
                .stdin
                .clone()
                .unwrap(),
        )
        .unwrap();
        for marker in MARKERS {
            assert!(
                !stdin.contains(marker),
                "{marker} reached the model: {stdin}"
            );
        }
        assert!(stdin.len() <= 2048, "{}", stdin.len());
        assert!(stdin.is_ascii(), "{stdin}");
        // The record shows what the model was asked, and the post still names the test.
        assert_eq!(out.report["model_input"], stdin.as_str());
        assert!(fake.posts()[0].body.contains("marker_test_name_xyz"));
    }

    #[test]
    fn the_step_summary_is_one_line_per_field() {
        let report = json!({
            "url": "https://example/\nx",
            "attempt": 1,
            "decision": "report",
            "cause": "line one\n## injected heading\u{2028}@everyone",
            "reran": false,
            "posted": true,
            "verdict": null,
            "errors": ["first\nsecond"],
        });
        let text = step_summary(&report);
        assert_eq!(text.lines().count(), 6, "{text}");
        assert!(text.contains("@\u{200b}everyone"), "{text:?}");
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
            vec!["ci-triage", "--run-id", "42", "--repo", "o/r", "--workflow"],
            vec!["ci-triage", "--run-id", "--repo", "o/r"],
        ] {
            assert_eq!(exit_of(&bad, &fake), 2, "args {bad:?}");
        }
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn help_prints_the_usage_and_exits_zero_without_any_call() {
        let fake = FakeRunner::new(vec![]);
        assert_eq!(exit_of(&["--help"], &fake), 0);
        assert!(fake.calls().is_empty());
    }

    // -- the real runner, against platform binaries only -------------------------------------------

    fn platform(bin: &str) -> Option<String> {
        crate::which::resolve_binary(bin)
    }

    fn cmd(
        program: String,
        args: &[&str],
        stdin: Option<&[u8]>,
        timeout: Duration,
        cap: usize,
    ) -> Cmd {
        Cmd {
            program,
            args: args.iter().map(|s| s.to_string()).collect(),
            stdin: stdin.map(<[u8]>::to_vec),
            timeout,
            max_output: cap,
            env: Vec::new(),
        }
    }

    #[test]
    fn a_hanging_child_is_killed_at_the_bound() {
        let Some(sleep) = platform("sleep") else {
            eprintln!("SKIP: sleep is not on PATH");
            return;
        };
        let started = Instant::now();
        let result = ProcessRunner.run(cmd(sleep, &["30"], None, Duration::from_millis(300), 1024));
        assert!(matches!(result, CmdResult::Timeout), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_plain_command_roundtrips_stdin_and_a_non_zero_exit_is_reported() {
        let Some(cat) = platform("cat") else {
            eprintln!("SKIP: cat is not on PATH");
            return;
        };
        let result = ProcessRunner.run(cmd(
            cat,
            &[],
            Some(b"roundtrip"),
            Duration::from_secs(10),
            1024,
        ));
        match result {
            CmdResult::Ok(out) => assert_eq!(out, b"roundtrip"),
            other => panic!("expected Ok, got {other:?}"),
        }
        let Some(false_) = platform("false") else {
            eprintln!("SKIP: false is not on PATH");
            return;
        };
        let result = ProcessRunner.run(cmd(false_, &[], None, Duration::from_secs(10), 1024));
        match result {
            CmdResult::Exit(1, _) => {}
            other => panic!("expected Exit(1), got {other:?}"),
        }
    }

    #[test]
    fn a_program_that_does_not_exist_is_a_spawn_error() {
        let result = ProcessRunner.run(cmd(
            "definitely-not-a-program-cort-evals".to_string(),
            &[],
            None,
            Duration::from_secs(5),
            1024,
        ));
        assert!(matches!(result, CmdResult::Spawn(_)), "{result:?}");
    }

    #[test]
    fn an_output_over_the_cap_overflows_rather_than_truncates() {
        let Some(cat) = platform("cat") else {
            eprintln!("SKIP: cat is not on PATH");
            return;
        };
        let result = ProcessRunner.run(cmd(
            cat,
            &[],
            Some(&[b'x'; 4096]),
            Duration::from_secs(10),
            16,
        ));
        assert!(matches!(result, CmdResult::Overflow), "{result:?}");
    }

    #[test]
    fn a_child_that_fills_stderr_first_does_not_deadlock_the_runner() {
        let Some(sh) = platform("sh") else {
            eprintln!("SKIP: sh is not on PATH");
            return;
        };
        let started = Instant::now();
        let result = ProcessRunner.run(cmd(
            sh,
            &[
                "-c",
                "head -c 300000 /dev/zero | tr '\\0' 'e' >&2; echo done",
            ],
            None,
            Duration::from_secs(20),
            1024,
        ));
        match result {
            CmdResult::Ok(out) => assert_eq!(out, b"done\n"),
            other => panic!("expected Ok(done), got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_child_starts_from_a_cleared_environment_plus_what_it_is_given() {
        let Some(sh) = platform("sh") else {
            eprintln!("SKIP: sh is not on PATH");
            return;
        };
        // `cargo test` runs with a populated environment (PATH, HOME, CARGO_*): none of it may
        // reach the child except what the Cmd carries. Shell builtins only, so the cleared PATH
        // cannot hide a helper binary.
        let script = "echo \"home=${HOME-unset} path=${PATH-unset} cargo=${CARGO_MANIFEST_DIR-unset} only=${ONLY_THIS-unset}\"";
        let mut c = cmd(
            sh,
            &["-c", script],
            None,
            Duration::from_secs(10),
            64 * 1024,
        );
        c.env = vec![("ONLY_THIS".to_string(), "kept".to_string())];
        match ProcessRunner.run(c) {
            CmdResult::Ok(out) => {
                let text = String::from_utf8(out).unwrap();
                assert!(text.contains("home=unset"), "{text}");
                assert!(text.contains("cargo=unset"), "{text}");
                assert!(text.contains("only=kept"), "{text}");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }
}
