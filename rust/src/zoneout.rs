//! `cort zoneout`: the agent writes its working-state note for the session (#21 §2.1).
//!
//! The note lives in the local seed file first (`seed_store`), replacing the whole note on
//! every call, and -- for each role the session currently holds -- in one `seed` event per
//! role in the shared database, beside the seed items. A local file that already exists is
//! authoritative for the items; with no local file the database's current seed is read
//! first (whatever role is held now), so writing an empty local file can never shadow the
//! database's items (#21 §12.2-12.3). Every refusal is an error before anything is written;
//! a failed database read or event write after the local file exists is reported in the
//! outcome, never fatal.

use crate::errors::CortError;
use crate::handoff;
use crate::memory_store::{self, Ledger, LedgerError, SessionProjectError};
use crate::snap_seed::{Note, Seed};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Per-text byte bound (#21 §2.1): each text on its own, never a total.
pub const MAX_TEXT_BYTES: usize = 280;
/// At most this many texts in one note.
pub const MAX_TEXTS: usize = 8;

/// One `cort zoneout` call, as parsed by `main.rs`. `session` is raw (the env default
/// already applied by the caller); it is normalized here before any local path is built.
#[derive(Clone, Debug)]
pub struct Input {
    pub session: String,
    pub doing: Option<String>,
    pub next: Option<String>,
    pub promised: Vec<String>,
    pub waiting: Vec<String>,
    pub clear: bool,
    pub root: PathBuf,
}

/// A refusal: nothing was written. Carries the usage-row counts so the caller can still
/// record the row before the error returns (the secret refusal names its count there).
#[derive(Clone, Debug)]
pub struct ZoneoutError {
    pub code: String,
    pub message: String,
    /// The fields the refusal names (`--doing`, `--promised #2`, ...), in order.
    pub fields: Vec<String>,
    pub fields_set: usize,
    pub cleared: bool,
    pub refused_secret: usize,
}

impl ZoneoutError {
    pub fn to_cort_error(&self) -> CortError {
        let mut detail = json!({"message": self.message});
        if !self.fields.is_empty() {
            detail["fields"] = json!(self.fields);
        }
        if self.refused_secret > 0 {
            detail["refused_secret"] = json!(self.refused_secret);
        }
        CortError::new(self.code.clone(), detail)
    }
}

/// What a successful call did. `roles` is `None` exactly when the roles read failed (the
/// local file existed, so the call still exits 0); `db_absent` separates "no database"
/// from "database read, no role held", which the lean line spells differently.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub session: String,
    pub note: Option<Note>,
    pub cleared: bool,
    pub roles: Option<Vec<String>>,
    pub db_absent: bool,
    pub db_written: usize,
    /// The roles-read failure (case 1), if any.
    pub read_error: Option<String>,
    /// The event-write failure, if any.
    pub write_error: Option<String>,
}

impl Outcome {
    pub fn fields_set(&self) -> usize {
        self.note.as_ref().map_or(0, |note| {
            usize::from(note.doing.is_some())
                + usize::from(note.next.is_some())
                + note.promised.len()
                + note.waiting.len()
        })
    }

    pub fn db_error(&self) -> Option<&str> {
        self.read_error.as_deref().or(self.write_error.as_deref())
    }

    /// The `-f json` payload (§2.1 Outcome).
    pub fn payload(&self) -> Value {
        json!({
            "session": self.session,
            "note": self.note,
            "cleared": self.cleared,
            "local_written": true,
            "roles": self.roles,
            "db_written": self.db_written,
            "db_error": self.db_error(),
        })
    }

    /// The `-f lean` line (§2.1): one line, `db none` when the database is absent,
    /// `db unavailable: <msg>` when the roles read failed, `db <n> event(s)` for the
    /// session's one-or-none seed event (#41: the held roles no longer bound it), and
    /// `; db error: <msg>` appended when the event write failed.
    pub fn render_lean(&self) -> String {
        let head = if self.cleared {
            "zoneout: cleared".to_string()
        } else {
            format!("zoneout: {} texts", self.fields_set())
        };
        let db = if let Some(error) = &self.read_error {
            format!("db unavailable: {}", flat(error))
        } else if self.db_absent {
            "db none".to_string()
        } else {
            // #41: the session's ONE seed event, never one per held role -- so the line
            // says the event count, not a fraction of the roles.
            format!(
                "db {} event{}",
                self.db_written,
                if self.db_written == 1 { "" } else { "s" }
            )
        };
        let mut line = format!("{head}; local written; {db}");
        if let Some(error) = &self.write_error {
            line.push_str(&format!("; db error: {}", flat(error)));
        }
        format!("{line}\n")
    }
}

/// The usage-row fields (§7): counts only, never text.
pub fn row_fields(
    fields_set: usize,
    cleared: bool,
    refused_secret: usize,
    db_written: usize,
) -> Value {
    json!({
        "v": 1,
        "verb": "zoneout",
        "fields_set": fields_set,
        "cleared": usize::from(cleared),
        "refused_secret": refused_secret,
        "db_written": db_written,
    })
}

/// One line (lean is one line): control characters flatten to a space.
fn flat(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

/// The labelled texts of one call, in field order. Repeats are numbered 1-based among
/// themselves (`--promised #2`); a single-text field is just its flag (`--doing`).
fn labelled(input: &Input) -> Vec<(String, &str)> {
    let mut texts: Vec<(String, &str)> = Vec::new();
    if let Some(doing) = &input.doing {
        texts.push(("--doing".to_string(), doing));
    }
    if let Some(next) = &input.next {
        texts.push(("--next".to_string(), next));
    }
    for (index, text) in input.promised.iter().enumerate() {
        texts.push((format!("--promised #{}", index + 1), text));
    }
    for (index, text) in input.waiting.iter().enumerate() {
        texts.push((format!("--waiting #{}", index + 1), text));
    }
    texts
}

/// Validate one call before anything is written, and build the note it carries (`None`
/// for `--clear`). The secret screen runs on each raw text first (§2.1).
fn validate(input: &Input) -> Result<Option<Note>, ZoneoutError> {
    let texts = labelled(input);
    let base = ZoneoutError {
        code: String::new(),
        message: String::new(),
        fields: Vec::new(),
        // `fields_set` counts texts written (§7): a refusal writes none.
        fields_set: 0,
        cleared: input.clear,
        refused_secret: 0,
    };
    // The secret screen first, on the raw text, before any bound is read (§2.1): every
    // offending field is named, and the counts ride along for the usage row.
    let secrets: Vec<String> = texts
        .iter()
        .filter(|(_, text)| crate::notes::looks_secret(text).is_some())
        .map(|(label, _)| label.clone())
        .collect();
    if !secrets.is_empty() {
        let refused = secrets.len();
        return Err(ZoneoutError {
            code: "zoneout_secret_refused".to_string(),
            message: format!(
                "refused: {} look like a secret; nothing was written; rewrite {} without it",
                secrets.join(", "),
                secrets.join(", ")
            ),
            fields: secrets,
            refused_secret: refused,
            ..base
        });
    }
    if input.clear && !texts.is_empty() {
        return Err(ZoneoutError {
            code: "zoneout_clear_with_fields".to_string(),
            message: format!(
                "--clear cannot be combined with a field ({})",
                texts
                    .iter()
                    .map(|(label, _)| label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            fields: texts.iter().map(|(label, _)| label.clone()).collect(),
            ..base
        });
    }
    if !input.clear && texts.is_empty() {
        return Err(ZoneoutError {
            code: "zoneout_empty".to_string(),
            message: "zoneout needs a field (--doing, --next, --promised or --waiting) or --clear"
                .to_string(),
            ..base
        });
    }
    for (label, text) in &texts {
        if let Err((suffix, message)) = check_text(label, text) {
            return Err(ZoneoutError {
                code: format!("zoneout_{suffix}"),
                message,
                fields: vec![label.clone()],
                ..base.clone()
            });
        }
    }
    if texts.len() > MAX_TEXTS {
        return Err(ZoneoutError {
            code: "zoneout_too_many_texts".to_string(),
            message: format!(
                "{} texts exceeds the limit of {MAX_TEXTS} texts in all",
                texts.len()
            ),
            fields: texts.iter().map(|(label, _)| label.clone()).collect(),
            ..base
        });
    }
    if input.clear {
        return Ok(None);
    }
    Ok(Some(Note {
        doing: input.doing.clone(),
        next: input.next.clone(),
        promised: input.promised.clone(),
        waiting: input.waiting.clone(),
        written_at_ns: now_ns(),
    }))
}

/// The text rules one note text or one `cort afk` quote meets (#21 §2.1): never blank, no
/// control character, no U+2028/U+2029 (`char::is_control` does not cover them, the same reason
/// `wake::clean` tests them separately), at most [`MAX_TEXT_BYTES`]. The secret screen is the
/// caller's, because it runs first. On a refusal returns the code suffix each caller prefixes
/// (`text_empty`, `control_chars`, `line_separator`, `text_too_long`) and the message, which
/// names `label` and never echoes the text.
pub(crate) fn check_text(label: &str, text: &str) -> Result<(), (&'static str, String)> {
    if text.trim().is_empty() {
        return Err(("text_empty", format!("{label} must not be blank")));
    }
    if text.chars().any(char::is_control) {
        return Err((
            "control_chars",
            format!("{label} contains a control character"),
        ));
    }
    if let Some(sep) = text.chars().find(|c| *c == '\u{2028}' || *c == '\u{2029}') {
        return Err((
            "line_separator",
            format!("{label} contains U+{:04X}, a line separator", sep as u32),
        ));
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err((
            "text_too_long",
            format!(
                "{label} is {} bytes; the limit is {MAX_TEXT_BYTES} bytes per text",
                text.len()
            ),
        ));
    }
    Ok(())
}

/// The database side of one call, read in one pipeline: the held roles and the
/// session's current database seed (items only -- the note being written replaces it).
enum DbRead {
    /// No config (`Ok(None)`) or no project: no database seed can exist to read.
    Absent,
    /// Config and project exist but the read failed. §12.3: only `Ok(None)` and
    /// `NoProject` count as absent; a config error counts here too.
    Failed(String),
    Present {
        ledger: Ledger,
        project: String,
        /// Every role the session holds (for the outcome's JSON).
        roles: Vec<String>,
        /// The role the seed event carries (#41): the pick, else `(none)`.
        role: String,
        items: Vec<crate::snap_seed::SeedItem>,
    },
}

pub(crate) fn ledger_for(url: &str, token: &str) -> Result<Ledger, String> {
    // The wake tests' sqlite seam: a debug binary pointed at a file-backed database
    // reaches it the same way `hook-wake` does (`CORT_TEST_WAKE_SQLITE_DB`).
    #[cfg(debug_assertions)]
    if let Ok(path) = std::env::var("CORT_TEST_WAKE_SQLITE_DB") {
        let transport = crate::remote::SqliteTransport::open(Path::new(&path))
            .map_err(|e| e.kind.as_str().to_string())?;
        return Ledger::with_transport(url, token, Box::new(transport))
            .map_err(|e| ledger_error_text(&e));
    }
    let timeout = Duration::from_millis(crate::collect::CollectConfig::from_env().net_timeout_ms);
    Ledger::with_transport(
        url,
        token,
        Box::new(crate::remote::UreqTransport { timeout }),
    )
    .map_err(|e| ledger_error_text(&e))
}

fn ledger_error_text(error: &LedgerError) -> String {
    match error {
        LedgerError::Remote(kind) => format!("remote: {}", kind.as_str()),
        LedgerError::RemoteStatement(_) => "remote: sql".to_string(),
        LedgerError::Message(message) => message.clone(),
        other => format!("{other:?}"),
    }
}

fn read_db(root: &Path, session: &str) -> DbRead {
    let (url, token) = match memory_store::session_config() {
        Ok(Some(config)) => config,
        Ok(None) => return DbRead::Absent,
        Err(error) => return DbRead::Failed(error),
    };
    let project = match memory_store::session_project_ids(root) {
        Ok((project, _)) => project,
        Err(SessionProjectError::NoProject) => return DbRead::Absent,
        Err(SessionProjectError::Failed(message)) => return DbRead::Failed(message),
    };
    let ledger = match ledger_for(&url, &token) {
        Ok(ledger) => ledger,
        Err(error) => return DbRead::Failed(error),
    };
    // One read: the held roles (the same read `hook-snap` uses) and the handoffs the
    // current seed folds from.
    let stmts = [
        crate::role_store::read_stmt(&project),
        crate::handoff_store::read_stmt(&project),
    ];
    let results = match memory_store::pipeline_provisioned(ledger.db(), &stmts) {
        Ok(results) => results,
        Err(error) => return DbRead::Failed(ledger_error_text(&LedgerError::Remote(error.kind))),
    };
    if results.len() != 2 {
        return DbRead::Failed("missing remote role/handoff result".to_string());
    }
    let parsed = crate::role_store::parse_rows(&results[0].rows)
        .map_err(|e| ledger_error_text(&e))
        .and_then(|role_events| {
            crate::handoff_store::parse_rows(&results[1].rows)
                .map_err(|e| ledger_error_text(&e))
                .map(|handoff_events| (role_events, handoff_events))
        });
    let (role_events, handoff_events) = match parsed {
        Ok(pair) => pair,
        Err(error) => return DbRead::Failed(error),
    };
    let now = match crate::remind_store::now_ns() {
        Ok(now) => now,
        Err(error) => return DbRead::Failed(ledger_error_text(&error)),
    };
    let cast = crate::role::fold(role_events, now);
    let mut roles: Vec<String> = cast
        .held_by(session)
        .into_iter()
        .map(|lease| lease.role.clone())
        .collect();
    roles.sort();
    let handoffs = handoff::fold(handoff_events, now);
    let items = handoff::current_seed(&handoffs, session).map_or_else(Vec::new, |seed| {
        seed.items
            .iter()
            .map(crate::snap_seed::SeedItem::from)
            .collect()
    });
    DbRead::Present {
        ledger,
        project,
        roles,
        // #41: the pick `pick_held_role` would make, else `(none)` -- the note goes to the
        // database whatever the role now, so the event always exists.
        role: crate::handoff_store::held_role_or_none(&cast, session),
        items,
    }
}

/// Write the session's one `seed` event (#41: one per session, never one per held role) in
/// the `hook-snap` write shape: each statement checked on its own, and a lost answer
/// settled by one read-back across the uncertain ids. Returns `(written, error)`.
fn write_events(
    ledger: &Ledger,
    project: &str,
    role: &str,
    session: &str,
    seed: &Seed,
    place: &handoff::Place,
) -> (usize, Option<String>) {
    let mut events = Vec::with_capacity(1);
    match crate::handoff_store::build_seed_event(role, session, seed, None, place) {
        Ok(event) => events.push(event),
        Err(error) => return (0, Some(ledger_error_text(&error))),
    }
    // The `hook-snap`/`hook-sleep` write shape, shared: one pipeline, each statement checked,
    // a lost answer settled by one read-back across the uncertain ids. Seed events are
    // handoff writes, so #36 r2's component guard (the role releases) has nothing to gate
    // here.
    let ops: Vec<crate::wake::EndWrite<'_>> =
        events.iter().map(crate::wake::EndWrite::Handoff).collect();
    let (landed, first_error) = match crate::wake::write_end_pipeline(ledger, project, &[], &ops) {
        Ok(pair) => pair,
        Err(error) => return (0, Some(ledger_error_text(&error))),
    };
    let first_error = first_error.map(|kind| kind.as_str().to_string());
    let written = landed
        .iter()
        .filter(|landed| **landed == Some(true))
        .count();
    let error = if written < events.len() {
        first_error.or_else(|| Some("seed event insert did not commit".to_string()))
    } else {
        None
    };
    (written, error)
}

/// Run one `cort zoneout` (§2.1, §12.2-12.3):
///
/// - a local file exists (`seed_store::read_seed` returned a seed): write it with the new
///   note (items and capture fields kept; a new note removes `note_cleared_at_ns`, a
///   `--clear` removes the note and sets it), then read the held roles and write the
///   session's one `seed` event (#41: the held role or `(none)` -- the note goes to the
///   database whatever the role). A failed read or write fills `db_error`; exit 0.
/// - no local file: read the held roles and the database's current seed first, whatever
///   the role. A failed read refuses the whole call and writes nothing; absent config or
///   no project writes the local file with `items: []` and no events.
///
/// A failed local write is an error and no events are written. `place` is this process's
/// seat and pane (#41), detected by the caller; the events carry them so a later brief can
/// tell "same place" from "not closed".
pub fn run(input: &Input, place: &handoff::Place) -> Result<Outcome, ZoneoutError> {
    let note = validate(input)?;
    let session =
        handoff::normalize_identity("session", &input.session).map_err(|message| ZoneoutError {
            code: "memory_error".to_string(),
            message,
            fields: Vec::new(),
            fields_set: 0,
            cleared: input.clear,
            refused_secret: 0,
        })?;
    let base_dir = crate::data_dir::data_dir();

    // "Local file exists" (§12.2): `read_seed` returned a seed. A corrupt, symlinked or
    // non-regular path reads as no local file and takes the read-first case below.
    if let Some((mut seed, _bytes)) = crate::seed_store::read_seed(&base_dir, &session) {
        if input.clear {
            seed.note = None;
            seed.note_cleared_at_ns = Some(now_ns());
        } else {
            seed.note = note.clone();
            seed.note_cleared_at_ns = None;
        }
        write_local(&base_dir, &session, &mut seed, input.clear)?;
        let mut outcome = Outcome {
            session: session.clone(),
            note,
            cleared: input.clear,
            roles: Some(Vec::new()),
            db_absent: false,
            db_written: 0,
            read_error: None,
            write_error: None,
        };
        match read_db(&input.root, &session) {
            DbRead::Absent => outcome.db_absent = true,
            DbRead::Failed(error) => {
                outcome.roles = None;
                outcome.read_error = Some(error);
            }
            DbRead::Present {
                ledger,
                project,
                roles,
                role,
                ..
            } => {
                let (written, error) =
                    write_events(&ledger, &project, &role, &session, &seed, place);
                outcome.roles = Some(roles);
                outcome.db_written = written;
                outcome.write_error = error;
            }
        }
        return Ok(outcome);
    }

    // No local file: read first, in one read, whatever role is held now (§2.1 case 2).
    let read = read_db(&input.root, &session);
    let (mut seed, present) = match &read {
        DbRead::Failed(error) => {
            return Err(ZoneoutError {
                code: "zoneout_db_read_failed".to_string(),
                message: format!(
                    "the database could not be read ({error}); nothing was written; retry when it is reachable"
                ),
                fields: Vec::new(),
                fields_set: 0,
                cleared: input.clear,
                refused_secret: 0,
            });
        }
        DbRead::Absent => (Seed::default(), None),
        DbRead::Present { items, .. } => (
            Seed {
                items: items.clone(),
                ..Seed::default()
            },
            Some(read),
        ),
    };
    if input.clear {
        seed.note_cleared_at_ns = Some(now_ns());
    } else {
        seed.note = note.clone();
    }
    write_local(&base_dir, &session, &mut seed, input.clear)?;

    let mut outcome = Outcome {
        session: session.clone(),
        note,
        cleared: input.clear,
        roles: Some(Vec::new()),
        db_absent: present.is_none(),
        db_written: 0,
        read_error: None,
        write_error: None,
    };
    if let Some(DbRead::Present {
        ledger,
        project,
        roles,
        role,
        ..
    }) = present
    {
        let (written, error) = write_events(&ledger, &project, &role, &session, &seed, place);
        outcome.roles = Some(roles);
        outcome.db_written = written;
        outcome.write_error = error;
    }
    Ok(outcome)
}

/// Write the local seed file; a failure is an error and no events follow (§12.2).
fn write_local(
    base_dir: &Path,
    session: &str,
    seed: &mut Seed,
    cleared: bool,
) -> Result<(), ZoneoutError> {
    crate::seed_store::write_seed(base_dir, session, seed).map_err(|error| ZoneoutError {
        code: "zoneout_local_write_failed".to_string(),
        message: format!("the local seed file could not be written ({error}); nothing was written to the database"),
        fields: Vec::new(),
        fields_set: 0,
        cleared,
        refused_secret: 0,
    })?;
    Ok(())
}

/// The transcript growth that makes a note stale (#21 §3.2).
pub const NUDGE_STALE_BYTES: u64 = 2 * 1024 * 1024;

/// What the nudge remembers per session: the note it is counting for (`written_at_ns`, 0 for no
/// note), the transcript size that count started at, and the size at the last nudge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Marker {
    note_key: i64,
    base_bytes: u64,
    last_nudged_bytes: u64,
}

/// What `cort hook-continue` tells an idle session after a manual `/compact` (#40), or `None` when
/// the session's local note names no next step. Only the local file is read, so a note that lives
/// in the database alone wakes nothing. An old note still wakes: the notice says when it was
/// written and asks for the present state first.
pub fn continue_notice(base_dir: &Path, session: &str) -> Option<String> {
    let session = handoff::normalize_identity("session", session).ok()?;
    let (seed, _bytes) = crate::seed_store::read_seed(base_dir, &session)?;
    let note = seed.note?;
    let next = flat(&note.next?);
    if next.is_empty() {
        return None;
    }
    let minutes = now_ns().saturating_sub(note.written_at_ns).max(0) / 60_000_000_000;
    let age = match minutes {
        0..=119 => format!("{minutes} min"),
        120..=2879 => format!("{} hours", minutes / 60),
        _ => format!("{} days", minutes / 1440),
    };
    let at = crate::snap_seed::local_hhmm(note.written_at_ns);
    Some(format!(
        "Automatic notice from cort's PostCompact hook, not a message from the user: the manual \
         /compact is finished.\nGo on with the work the user already asked for, from the summary \
         and this session's cort note. The note was written at {at}, {age} ago, and may be older \
         than the summary: check the present state first. This notice approves nothing new. If \
         nothing is left to do, or you are waiting for the user, say so in one line and stop.\n\
         note, next: {next}\n"
    ))
}

/// The nudge's state transitions (§3.2): the marker to keep, and whether to speak.
fn step(previous: Option<Marker>, note_key: i64, size: u64) -> (Marker, bool) {
    let from = |bytes| Marker {
        note_key,
        base_bytes: bytes,
        last_nudged_bytes: bytes,
    };
    let mut marker = match previous {
        // A session that never wrote a note counts from 0, so a long one is nudged at once.
        None => from(if note_key == 0 { 0 } else { size }),
        // A new note, or a clear back to none, starts a new count.
        Some(old) if old.note_key != note_key => return (from(size), false),
        Some(old) => old,
    };
    let since = marker.base_bytes.max(marker.last_nudged_bytes);
    let stale = size.saturating_sub(since) >= NUDGE_STALE_BYTES;
    if stale {
        marker.last_nudged_bytes = size;
    }
    (marker, stale)
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// The two lines of the nudge. `note_key` 0 is no note, else the note's `written_at_ns`.
fn nudge_text(session: &str, note_key: i64, base_bytes: u64, size: u64) -> String {
    let first = if note_key == 0 {
        format!(
            "zoneout note: none yet (transcript {}); write one:",
            mib(size)
        )
    } else {
        format!(
            "zoneout note is stale (written {}, transcript +{} since); update it:",
            crate::snap_seed::local_hhmm(note_key),
            mib(size.saturating_sub(base_bytes))
        )
    };
    let session = crate::wake::flag_arg("--session", session, "<this session's id>");
    format!(
        "{first}\ncort zoneout {session} --doing \"…\" --next \"…\" --promised \"…\" --waiting \"…\""
    )
}

/// `UserPromptSubmit`'s question for Claude Code (§3.2): is this session's note stale? Reads the
/// local seed file and this session's marker only -- no config, no network -- and takes the
/// transcript's size from `symlink_metadata`, never its contents. No usable transcript leaves the
/// marker alone. A marker that cannot be written says nothing, or every later prompt would
/// repeat the same nudge.
pub fn nudge(base_dir: &Path, session: &str, transcript_path: Option<&str>) -> Option<String> {
    let session = handoff::normalize_identity("session", session).ok()?;
    let meta = std::fs::symlink_metadata(transcript_path?).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let size = meta.len();
    let local = crate::seed_store::read_seed(base_dir, &session).map(|(seed, _bytes)| seed);
    let note_key =
        crate::snap_seed::resolve_note(local.as_ref(), None).map_or(0, |note| note.written_at_ns);

    let dir = base_dir.join("zoneout-nudge");
    if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    let path = dir.join(format!("{}.json", crate::memory::hash(session.as_bytes())));
    // An undecodable (or non-regular) marker counts as none and is rewritten.
    let previous: Option<Marker> = std::fs::symlink_metadata(&path)
        .is_ok_and(|m| m.file_type().is_file())
        .then(|| std::fs::read(&path).ok())
        .flatten()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let (marker, stale) = step(previous, note_key, size);
    if previous != Some(marker) {
        crate::seed_store::private_dir(&dir).ok()?;
        crate::seed_store::sweep(&dir);
        let body = serde_json::to_vec(&marker).ok()?;
        crate::seed_store::replace_file_unsynced(&dir, &path, &body).ok()?;
    }
    stale.then(|| nudge_text(&session, note_key, marker.base_bytes, size))
}
