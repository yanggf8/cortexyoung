//! This machine's side of coming back (§4): what the prompt hook knows without a network read.
//! The open-question counts a session-start recall saw, the one `maybe-back` spawn per AFK
//! period (and the one `back-dot` spawn for an explicit `.` return, §4/#27), which session
//! holds each project's `coordinator` lease, and the one ask per period and session. All of
//! it is a trigger or a hint; the shared database stays the truth. Every failure is silent
//! and leaves the hook quiet. The hook writes nothing itself: a detached child does the one
//! write — a `maybe_back` for ordinary text, a guarded `back` only for the explicit `.`.

use crate::afk::{PromptKind, Status};
use crate::afk_snapshot::{self, Snapshot};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The line the coordinator gets while AFK with a `maybe_back` (§4).
pub const ASK_LINE: &str = "supervisor may be back: ask once \"are you back?\"; on yes, cort afk off --quote \"<their words>\", then ask the open questions one at a time, most important first, after closing stale ones";

/// The line an explicit `.` return gets (#27). It claims no success: the detached `back-dot`
/// child is asynchronous, so the line sends the reader to `cort afk status`.
pub const EXPLICIT_RETURN_LINE: &str = "supervisor explicit return (.): guarded afk-off requested for this period; verify with cort afk status";

fn key(parts: &str) -> String {
    crate::memory::hash(parts.as_bytes())[..16].to_string()
}

/// Create `dir/sub/<key>`; `true` only for the one caller that created it.
fn claim_marker(dir: &Path, sub: &str, name: &str) -> Option<PathBuf> {
    let parent = dir.join(sub);
    std::fs::create_dir_all(&parent).ok()?;
    let path = parent.join(key(name));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .ok()?;
    Some(path)
}

// ---- open-question counts ----

#[derive(Serialize, Deserialize)]
struct Count {
    open: usize,
    read_at_ns: i128,
}

fn here_path(dir: &Path, project: &str) -> PathBuf {
    dir.join("afk-questions").join(key(project))
}

fn all_path(dir: &Path) -> PathBuf {
    dir.join("afk-questions").join("all")
}

fn read_count(path: &Path) -> Option<Count> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_count(path: &Path, open: usize, read_at_ns: i128) {
    // A slower earlier read never replaces a newer count; a future stamp never blocks.
    let now = afk_snapshot::now_ns();
    if read_count(path).is_some_and(|old| old.read_at_ns <= now && old.read_at_ns > read_at_ns) {
        return;
    }
    if let Ok(body) = serde_json::to_string(&Count { open, read_at_ns }) {
        let _ = crate::data_dir::write_atomic(path, &body);
    }
}

/// Keep what a read counted. A count the read did not produce is left as it was.
pub fn write_counts(
    dir: &Path,
    project: &str,
    here: Option<usize>,
    all: Option<usize>,
    read_at_ns: i128,
) {
    if let Some(open) = here {
        write_count(&here_path(dir, project), open, read_at_ns);
    }
    if let Some(open) = all {
        write_count(&all_path(dir), open, read_at_ns);
    }
}

/// `(here, in all)`; `None` for a count no read has left on this machine.
pub fn read_counts(dir: &Path, project: &str) -> (Option<usize>, Option<usize>) {
    (
        read_count(&here_path(dir, project)).map(|c| c.open),
        read_count(&all_path(dir)).map(|c| c.open),
    )
}

fn may_be_back_line(here: Option<usize>, all: Option<usize>) -> String {
    let counts = match (here, all) {
        (Some(here), Some(all)) => format!("{here} open questions here, {all} in all"),
        _ => "open questions unknown".to_string(),
    };
    format!("the supervisor may be back (an unprefixed message arrived); {counts}: the coordinator confirms, see cort afk status")
}

// ---- the coordinator ----

fn coordinator_path(dir: &Path, project: &str) -> PathBuf {
    dir.join("afk-coordinator").join(key(project))
}

pub fn holds_coordinator(dir: &Path, project: &str, session: &str) -> bool {
    std::fs::read_to_string(coordinator_path(dir, project)).is_ok_and(|s| s == session)
}

/// What a lease read or write just showed about `session`: record it as the project's holder,
/// or forget it. Another session's record is not this session's to remove.
pub fn record_coordinator(dir: &Path, project: &str, session: &str, holds: bool) {
    let path = coordinator_path(dir, project);
    if holds {
        let _ = crate::data_dir::write_atomic(&path, session);
    } else if holds_coordinator(dir, project, session) {
        let _ = std::fs::remove_file(path);
    }
}

fn asked_path(dir: &Path, away_id: &str, session: &str) -> PathBuf {
    dir.join("afk-asked")
        .join(key(&format!("{away_id}\0{session}")))
}

/// Whether any `afk-coordinator/` record names `session`: the prompt hook's coordinator test,
/// from local files alone — a directory read, never a project resolution (which costs a git
/// subprocess on every non-spawning prompt).
pub fn holds_coordinator_anywhere(dir: &Path, session: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir.join("afk-coordinator")) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| std::fs::read_to_string(entry.path()).is_ok_and(|s| s == session))
}

/// A coordinator ask seen while rendering but not yet spent. The line is spent only by
/// [`Ask::commit`], which the caller runs as soon as stdout took its output: a lost output — a
/// failed write, the watchdog won, a wake errored after the peek, the brief's caps dropped the
/// line — spends nothing, and a later run asks again. Two simultaneous outputs
/// may both show the line before either commits; that is accepted, the marker still lands
/// exactly once per session and period.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    dir: PathBuf,
    session: String,
    away_id: String,
}

impl Ask {
    /// Spend the ask: create this period-and-session's marker. Idempotent — a second
    /// committer's marker already exists and that is success, not an error.
    pub fn commit(self) {
        let _ = claim_marker(
            &self.dir,
            "afk-asked",
            &format!("{}\0{}", self.away_id, self.session),
        );
    }
}

/// The [`Ask`] when eligible, without spending it. Only an AFK state carries an away id and
/// a `maybe_back_at`; `eligible` is the caller's coordinator test (the project's record for a
/// database read, any record for the prompt hook).
fn peek_ask(
    dir: &Path,
    session: &str,
    maybe_back_at: Option<i128>,
    away_id: Option<&str>,
    eligible: impl FnOnce() -> bool,
) -> Option<Ask> {
    let away_id = away_id?;
    if maybe_back_at.is_none() || asked_path(dir, away_id, session).exists() || !eligible() {
        return None;
    }
    Some(Ask {
        dir: dir.to_path_buf(),
        session: session.to_string(),
        away_id: away_id.to_string(),
    })
}

/// [`peek_ask`] for a state read from the database (wake, recall): the session must hold this
/// project's coordinator lease.
pub fn peek_ask_for(dir: &Path, project: &str, session: &str, status: &Status) -> Option<Ask> {
    peek_ask(
        dir,
        session,
        status.maybe_back_at,
        status.away_id.as_deref(),
        || holds_coordinator(dir, project, session),
    )
}

/// [`peek_ask`] from local files alone (the prompt hook): the asked marker first, then
/// whether any `afk-coordinator/` record names this session. No project is resolved.
pub fn peek_ask_local(
    dir: &Path,
    session: &str,
    maybe_back_at: Option<i128>,
    away_id: Option<&str>,
) -> Option<Ask> {
    peek_ask(dir, session, maybe_back_at, away_id, || {
        holds_coordinator_anywhere(dir, session)
    })
}

// ---- the prompt ----

/// How the `maybe-back` (and `back-dot`) child is started. A trait so the once-per-period
/// rules are proved without spawning a process.
pub trait MaybeBackSpawner {
    fn spawn(
        &mut self,
        session: &str,
        sha: &str,
        away_id: &str,
        harness: &str,
    ) -> std::io::Result<()>;

    /// Start the `back-dot` child for an explicit `.` return (#27). The default refuses:
    /// a spawner that only knows `maybe-back` never silently downgrades the explicit
    /// signal to a `maybe_back`.
    fn spawn_back_dot(
        &mut self,
        _session: &str,
        _sha: &str,
        _away_id: &str,
        _harness: &str,
    ) -> std::io::Result<()> {
        Err(std::io::Error::other(
            "back-dot spawning is not supported by this spawner",
        ))
    }
}

/// The real children: `cort afk maybe-back` and `cort afk back-dot`, detached with null
/// stdio and never waited on. They carry the away id that triggered them, so a child
/// delayed past `off` and a new `on` records nothing in the new period (the store checks
/// the id against its newest state event).
pub struct DetachedMaybeBack;

fn detached_afk_child(
    verb: &str,
    session: &str,
    sha: &str,
    away_id: &str,
    harness: &str,
) -> std::io::Result<()> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    // `=` forms: a session id that starts with `-` stays a value.
    command.args(["afk", verb]).args([
        format!("--session={session}"),
        format!("--prompt-sha256={sha}"),
        format!("--away-id={away_id}"),
        format!("--harness={harness}"),
    ]);
    crate::heal::spawn_detached(command)
}

impl MaybeBackSpawner for DetachedMaybeBack {
    fn spawn(
        &mut self,
        session: &str,
        sha: &str,
        away_id: &str,
        harness: &str,
    ) -> std::io::Result<()> {
        detached_afk_child("maybe-back", session, sha, away_id, harness)
    }

    fn spawn_back_dot(
        &mut self,
        session: &str,
        sha: &str,
        away_id: &str,
        harness: &str,
    ) -> std::io::Result<()> {
        detached_afk_child("back-dot", session, sha, away_id, harness)
    }
}

/// Whether this run is a dispatched/headless one, never the supervisor (§11, intercepted
/// 2026-12-11): the entrypoint starts `sdk-` (an `sdk-cli` dispatch), or `CORT_WAKE_CLAIM=0`
/// (trimmed, as [`crate::wake::no_claim_reason`] reads it; what dispatch wrappers set). Not
/// every non-`cli` entrypoint: a desktop or IDE session can be the supervisor typing.
pub fn is_headless(entrypoint: Option<&str>, wake_claim: Option<&str>) -> bool {
    entrypoint.is_some_and(|e| e.starts_with("sdk-")) || wake_claim.map(str::trim) == Some("0")
}

/// Whether the explicit `.` return is recognised (#27): `CORT_AFK_DOT_RETURN=0` (trimmed)
/// opts out, and a `.` then falls back to an ordinary return (`maybe_back`); anything else
/// — unset included — keeps the convention.
pub fn dot_return_enabled(dot_return: Option<&str>) -> bool {
    dot_return.map(str::trim) != Some("0")
}

pub struct PromptInput<'a> {
    pub session: Option<&'a str>,
    /// The payload's prompt text; empty when it carries none.
    pub prompt: &'a str,
    pub harness: &'a str,
    /// `CLAUDE_CODE_ENTRYPOINT` as the hook environment carries it.
    pub entrypoint: Option<&'a str>,
    /// `CORT_WAKE_CLAIM` as the hook environment carries it.
    pub wake_claim: Option<&'a str>,
    /// `CORT_AFK_DOT_RETURN` as the hook environment carries it (`0` opts out of the
    /// explicit `.` return, #27; see [`dot_return_enabled`]).
    pub dot_return: Option<&'a str>,
}

pub struct PromptAfk {
    /// The snapshot as read: `afk`, `present`, `unknown` or `stale`.
    pub state: &'static str,
    /// The prompt matched the not-a-return list.
    pub prefixed: bool,
    /// A dispatched run (`sdk-` entrypoint or `CORT_WAKE_CLAIM=0`): never a return, never
    /// spawns, never takes the coordinator's ask line.
    pub headless: bool,
    /// This prompt started the period's `maybe-back`.
    pub spawned: bool,
    /// This prompt started the period's `back-dot` child (an explicit `.` return, #27);
    /// `false` when the spawn was not attempted or failed, mirroring `spawned`.
    pub explicit_return: bool,
    /// Context lines to add, possibly none.
    pub lines: Vec<String>,
    /// The coordinator ask this prompt shows, unspent: the caller commits it only after its
    /// output was written (see [`Ask`]).
    pub ask: Option<Ask>,
}

/// One `UserPromptSubmit`, from local files only. `project` is resolved only for a prompt that
/// spawned (once per AFK period and machine), because resolving it costs a git subprocess: the
/// coordinator ask is decided from local files alone ([`peek_ask_local`]). The hook writes
/// nothing itself; the detached child does the one write — a guarded `back` only on the
/// explicit `.` (#27), never for ordinary text.
pub fn on_prompt(
    dir: &Path,
    input: &PromptInput,
    project: impl FnOnce() -> Option<String>,
    now_ns: i128,
    spawner: &mut dyn MaybeBackSpawner,
) -> PromptAfk {
    // The opt-out downgrades an explicit `.` to an ordinary return here, at the edge that
    // holds the environment, so `return_kind` stays a pure function of the text.
    let kind = match crate::afk::return_kind(input.prompt) {
        PromptKind::ExplicitReturn if !dot_return_enabled(input.dot_return) => PromptKind::Return,
        kind => kind,
    };
    let (state, snapshot): (_, Option<Snapshot>) = match afk_snapshot::read(dir, now_ns) {
        afk_snapshot::Read::Known(s) if s.afk => ("afk", Some(s)),
        afk_snapshot::Read::Known(_) => ("present", None),
        afk_snapshot::Read::Stale => ("stale", None),
        afk_snapshot::Read::Unknown => ("unknown", None),
    };
    let mut out = PromptAfk {
        state,
        prefixed: kind == PromptKind::NotAReturn,
        headless: is_headless(input.entrypoint, input.wake_claim),
        spawned: false,
        explicit_return: false,
        lines: Vec::new(),
        ask: None,
    };
    if out.headless {
        return out;
    }
    let (Some(snapshot), Some(session)) = (snapshot, input.session) else {
        return out;
    };
    let Some(away_id) = snapshot.away_id.as_deref() else {
        return out;
    };
    if kind == PromptKind::ExplicitReturn {
        // Its own marker namespace, apart from `maybe-back`'s: a weak signal already
        // recorded this period never latches the explicit one out (#27). Marked before
        // spawning, so two quick `.`s spawn once.
        if let Some(marker) = claim_marker(dir, "afk-back-dot", away_id) {
            let sha = crate::memory::hash(input.prompt.as_bytes());
            if spawner
                .spawn_back_dot(session, &sha, away_id, input.harness)
                .is_ok()
            {
                out.explicit_return = true;
                out.lines.push(EXPLICIT_RETURN_LINE.to_string());
            } else {
                // Nothing was spawned: the next `.` retries.
                let _ = std::fs::remove_file(marker);
            }
        }
    } else if kind == PromptKind::Return {
        // Marked before spawning, so two quick prompts spawn once.
        if let Some(marker) = claim_marker(dir, "afk-maybe-back", away_id) {
            let sha = crate::memory::hash(input.prompt.as_bytes());
            if spawner.spawn(session, &sha, away_id, input.harness).is_ok() {
                out.spawned = true;
            } else {
                // Nothing was spawned: the period stays open for a later prompt.
                let _ = std::fs::remove_file(marker);
            }
        }
    }
    if out.spawned {
        // The one prompt in a period that resolves the project (for the counts line).
        let (here, all) = match project() {
            Some(project) => read_counts(dir, &project),
            None => (None, None),
        };
        out.lines.push(may_be_back_line(here, all));
    }
    // The ask needs no project: the asked marker, then any coordinator record naming this
    // session. Peeking spends nothing; the caller commits after its output is written. An
    // explicit `.` replaces the question — the guarded `back-dot` child already carries the
    // answer, and a failed child leaves the status AFK for the coordinator to act on.
    if kind != PromptKind::ExplicitReturn {
        if let Some(ask) = peek_ask_local(dir, session, snapshot.maybe_back_at, Some(away_id)) {
            out.lines.push(ASK_LINE.to_string());
            out.ask = Some(ask);
        }
    }
    out
}
