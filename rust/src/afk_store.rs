//! Storage for `cort afk`: append-only supervisor-presence events in the ledger's
//! Turso database (§1). The table is fleet-wide, never project-scoped: rows carry
//! no project, reads and writes touch no alias component, and the first write
//! (via the provisioned helpers, which create every table when the server
//! reports one missing) creates it. Writes use the ledger's checked-write rule
//! (insert by id, read the id back when the response is lost).

use crate::afk::{self, EventKind, PresenceEvent, Refusal, Status};
use crate::memory_store::{
    execute_provisioned, outcome_unknown, pipeline_provisioned, Ledger, LedgerError,
};
use crate::remote::{Cell, Stmt};
use serde_json::json;
use std::path::Path;

const INSERT: &str = "INSERT OR IGNORE INTO supervisor_presence (id, kind, at_ns, until_ns, note, quote, host, session, harness, prompt_sha256) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
const FIND: &str = "SELECT 1 FROM supervisor_presence WHERE id = ?";
const SELECT_ALL: &str =
    "SELECT id, kind, at_ns, until_ns, note, quote, host, session, harness, prompt_sha256 FROM supervisor_presence";

/// Open the shared ledger, honouring the wake tests' sqlite seam in debug
/// builds (`CORT_TEST_WAKE_SQLITE_DB`, the same seam `hook-wake` reaches): a
/// file-backed database stands in for the server. No config and no seam is the
/// ordinary `Ledger::open` refusal.
pub fn open_ledger() -> Result<Ledger, LedgerError> {
    #[cfg(debug_assertions)]
    if let Ok(path) = std::env::var("CORT_TEST_WAKE_SQLITE_DB") {
        let (url, token) = match crate::memory_store::session_config() {
            Ok(Some(config)) => config,
            Ok(None) => ("https://example.test".to_string(), "test".to_string()),
            Err(error) => return Err(LedgerError::Message(error)),
        };
        let transport = crate::remote::SqliteTransport::open(Path::new(&path))
            .map_err(|e| LedgerError::Remote(e.kind))?;
        return Ledger::with_transport(&url, &token, Box::new(transport));
    }
    Ledger::open()
}

fn refused(error: Refusal) -> LedgerError {
    LedgerError::Refused {
        code: error.code,
        message: error.message,
        detail: json!({"field": error.field}),
    }
}

/// A read before a write: a failure there means nothing was written.
fn not_recorded(error: LedgerError) -> LedgerError {
    match error {
        LedgerError::Remote(kind) => LedgerError::NotRecorded { kind },
        other => other,
    }
}

fn cell_text(row: &[Cell], index: usize) -> Option<String> {
    match row.get(index) {
        Some(Cell::Text(text)) => Some(text.clone()),
        _ => None,
    }
}

fn cell_ns(row: &[Cell], index: usize) -> Option<i128> {
    match row.get(index) {
        Some(Cell::Int(n)) => Some(i128::from(*n)),
        Some(Cell::Text(text)) => text.parse().ok(),
        _ => None,
    }
}

/// One optional text column: a null is absent; a non-text cell reads as absent
/// too, so one malformed optional column cannot fail the whole read.
fn cell_opt_text(row: &[Cell], index: usize) -> Option<String> {
    cell_text(row, index)
}

fn parse_row(row: &[Cell]) -> Result<PresenceEvent, LedgerError> {
    let invalid = || LedgerError::Message("invalid remote supervisor_presence row".into());
    let id = cell_text(row, 0)
        .filter(|id| !id.is_empty())
        .ok_or_else(invalid)?;
    let kind = cell_text(row, 1)
        .map(|raw| afk::parse_kind(&raw))
        .ok_or_else(invalid)?;
    let at_ns = cell_ns(row, 2).ok_or_else(invalid)?;
    Ok(PresenceEvent {
        id,
        kind,
        at_ns,
        until_ns: cell_ns(row, 3),
        note: cell_opt_text(row, 4),
        quote: cell_opt_text(row, 5),
        host: cell_opt_text(row, 6),
        session: cell_opt_text(row, 7),
        harness: cell_opt_text(row, 8),
        prompt_sha256: cell_opt_text(row, 9),
    })
}

/// Every presence event. The read carries no `CREATE`: when the server reports
/// the table missing, the tables are created and the read repeated, so a fresh
/// database answers with no events rather than an error.
pub fn read_events_with(ledger: &Ledger) -> Result<Vec<PresenceEvent>, LedgerError> {
    let results = pipeline_provisioned(ledger.db(), &[Stmt::new(SELECT_ALL, vec![])])
        .map_err(|e| LedgerError::Remote(e.kind))?;
    let rows = &results
        .first()
        .ok_or_else(|| LedgerError::Message("missing remote supervisor_presence result".into()))?
        .rows;
    rows.iter().map(|row| parse_row(row)).collect()
}

/// The folded state and the fold's `now`.
fn load(ledger: &Ledger) -> Result<(Status, Vec<PresenceEvent>), LedgerError> {
    let events = read_events_with(ledger)?;
    let now = crate::remind_store::now_ns()?;
    Ok((afk::fold(events.clone(), now), events))
}

/// The current fleet-wide status, read from the database (§1: nothing is
/// cached as truth).
pub fn status_with(ledger: &Ledger) -> Result<Status, LedgerError> {
    Ok(load(ledger)?.0)
}

pub fn status() -> Result<Status, LedgerError> {
    status_with(&open_ledger()?)
}

fn new_event(
    kind: EventKind,
    seed: &str,
    at_ns: i128,
    session: Option<String>,
    harness: Option<String>,
) -> PresenceEvent {
    let machine = crate::usage::machine_id();
    let digest = crate::memory::hash(
        format!("{}\0{seed}\0{machine}\0{at_ns}", afk::kind_name(kind)).as_bytes(),
    );
    PresenceEvent {
        id: digest[..16].to_string(),
        kind,
        at_ns,
        until_ns: None,
        note: None,
        quote: None,
        host: Some(crate::measure::host_name()),
        session,
        harness,
        prompt_sha256: None,
    }
}

fn opt_cell(text: &Option<String>) -> Cell {
    text.as_ref().map_or(Cell::Null, |t| Cell::Text(t.clone()))
}

/// Nanosecond instants are decimal text (as `remind` stores `due_at`): a
/// `--until` in a year past 2262 overflows a SQLite integer.
fn ns_cell(ns: Option<i128>) -> Cell {
    ns.map_or(Cell::Null, |ns| Cell::Text(ns.to_string()))
}

/// Insert one event by id. A lost response is settled by reading the id back:
/// found means it landed, absent means it did not, and an unreadable answer is
/// `OutcomeUnknown` with the id.
fn write_event(ledger: &Ledger, event: &PresenceEvent) -> Result<(), LedgerError> {
    let args = vec![
        Cell::Text(event.id.clone()),
        Cell::Text(afk::kind_name(event.kind).to_string()),
        ns_cell(Some(event.at_ns)),
        ns_cell(event.until_ns),
        opt_cell(&event.note),
        opt_cell(&event.quote),
        opt_cell(&event.host),
        opt_cell(&event.session),
        opt_cell(&event.harness),
        opt_cell(&event.prompt_sha256),
    ];
    match execute_provisioned(ledger.db(), INSERT, args) {
        Ok(result) if result.affected_row_count == 1 => Ok(()),
        Ok(result) if result.affected_row_count == 0 => Err(LedgerError::Message(format!(
            "presence event {} already exists; nothing was written",
            event.id
        ))),
        Ok(_) => Err(LedgerError::Message(
            "insert affected more than one row".into(),
        )),
        Err(error) if outcome_unknown(&error) => match ledger
            .db()
            .execute(FIND, vec![Cell::Text(event.id.clone())])
        {
            Ok(found) if !found.rows.is_empty() => Ok(()),
            Ok(_) => Err(LedgerError::NotRecorded { kind: error.kind }),
            Err(_) => Err(LedgerError::OutcomeUnknown {
                id: event.id.clone(),
                key: None,
                kind: error.kind,
            }),
        },
        Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
    }
}

fn clean_session(session: Option<&str>) -> Option<String> {
    session
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Record an `away` (`cort afk on`): always a new event, so `on` while already
/// AFK moves `since` (§2). Returns the status after the write.
pub fn on_with(
    ledger: &Ledger,
    quote: &str,
    until_ns: Option<i128>,
    note: Option<&str>,
    session: Option<&str>,
    harness: Option<&str>,
) -> Result<Status, LedgerError> {
    afk::validate_field("--quote", quote).map_err(refused)?;
    if let Some(note) = note {
        afk::validate_field("--note", note).map_err(refused)?;
    }
    let (_, prior) = load(ledger).map_err(not_recorded)?;
    let at_ns = crate::remind_store::now_ns()?;
    let mut event = new_event(
        EventKind::Away,
        quote,
        at_ns,
        clean_session(session),
        harness.map(str::to_string),
    );
    event.quote = Some(quote.to_string());
    event.note = note.map(str::to_string);
    event.until_ns = until_ns;
    write_event(ledger, &event)?;
    let mut events = prior;
    events.push(event);
    Ok(afk::fold(events, crate::remind_store::now_ns()?))
}

pub fn on(
    quote: &str,
    until_ns: Option<i128>,
    note: Option<&str>,
    session: Option<&str>,
    harness: Option<&str>,
) -> Result<Status, LedgerError> {
    on_with(&open_ledger()?, quote, until_ns, note, session, harness)
}

/// Record a `back` (`cort afk off`): written even while present, because it
/// records the words (§2). Returns the status after the write.
pub fn off_with(
    ledger: &Ledger,
    quote: &str,
    session: Option<&str>,
    harness: Option<&str>,
) -> Result<Status, LedgerError> {
    afk::validate_field("--quote", quote).map_err(refused)?;
    let (_, prior) = load(ledger).map_err(not_recorded)?;
    let at_ns = crate::remind_store::now_ns()?;
    let mut event = new_event(
        EventKind::Back,
        quote,
        at_ns,
        clean_session(session),
        harness.map(str::to_string),
    );
    event.quote = Some(quote.to_string());
    write_event(ledger, &event)?;
    let mut events = prior;
    events.push(event);
    Ok(afk::fold(events, crate::remind_store::now_ns()?))
}

pub fn off(
    quote: &str,
    session: Option<&str>,
    harness: Option<&str>,
) -> Result<Status, LedgerError> {
    off_with(&open_ledger()?, quote, session, harness)
}

/// Record a `maybe_back` (§4, written by the hook in a later ticket): the
/// prompt's sha256, never its text. Once per AFK period — when the folded
/// status already carries a `maybe_back_at` for the current `away`, nothing is
/// written and that status is returned.
pub fn maybe_back_with(
    ledger: &Ledger,
    session: Option<&str>,
    harness: Option<&str>,
    prompt_sha256: &str,
) -> Result<Status, LedgerError> {
    let (current, prior) = load(ledger).map_err(not_recorded)?;
    // Only while the database says AFK: the hook's snapshot may be minutes stale (§4).
    if !current.afk || current.maybe_back_at.is_some() {
        return Ok(current);
    }
    let at_ns = crate::remind_store::now_ns()?;
    let mut event = new_event(
        EventKind::MaybeBack,
        prompt_sha256,
        at_ns,
        clean_session(session),
        harness.map(str::to_string),
    );
    event.prompt_sha256 = Some(prompt_sha256.to_string());
    write_event(ledger, &event)?;
    let mut events = prior;
    events.push(event);
    Ok(afk::fold(events, crate::remind_store::now_ns()?))
}

pub fn maybe_back(
    session: Option<&str>,
    harness: Option<&str>,
    prompt_sha256: &str,
) -> Result<Status, LedgerError> {
    maybe_back_with(&open_ledger()?, session, harness, prompt_sha256)
}
