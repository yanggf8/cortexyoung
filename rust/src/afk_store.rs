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
#[cfg(debug_assertions)]
use std::path::Path;

const INSERT: &str = "INSERT OR IGNORE INTO supervisor_presence (id, kind, at_ns, until_ns, note, quote, host, session, harness, prompt_sha256) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
const FIND: &str = "SELECT 1 FROM supervisor_presence WHERE id = ?";
const SELECT_ALL: &str =
    "SELECT id, kind, at_ns, until_ns, note, quote, host, session, harness, prompt_sha256 FROM supervisor_presence";

/// Presence rides alongside the caller's other reads; never provisions on a hook read.
pub fn read_stmt() -> Stmt {
    Stmt::new(SELECT_ALL, vec![])
}

pub fn parse_rows(rows: &[Vec<Cell>], now_ns: i128) -> Result<Status, LedgerError> {
    let events = rows
        .iter()
        .map(|row| parse_row(row))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(afk::fold(events, now_ns))
}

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

fn invalid_row() -> LedgerError {
    LedgerError::Message("invalid remote supervisor_presence row".into())
}

/// A required nanosecond column: an integer, or decimal text that parses.
/// Anything else (a null, a missing cell, unparseable text) is invalid.
fn cell_ns(row: &[Cell], index: usize) -> Result<i128, LedgerError> {
    match row.get(index) {
        Some(Cell::Int(n)) => Ok(i128::from(*n)),
        Some(Cell::Text(text)) => text.parse().map_err(|_| invalid_row()),
        _ => Err(invalid_row()),
    }
}

/// An optional nanosecond column: a null is absent, but stored text that does
/// not parse is an error, exactly as for `at_ns` — never silently "no time
/// given" (which would also make `overdue` forever false).
fn cell_opt_ns(row: &[Cell], index: usize) -> Result<Option<i128>, LedgerError> {
    match row.get(index) {
        Some(Cell::Null) => Ok(None),
        Some(Cell::Int(n)) => Ok(Some(i128::from(*n))),
        Some(Cell::Text(text)) => text.parse().map(Some).map_err(|_| invalid_row()),
        None => Err(invalid_row()),
    }
}

fn parse_row(row: &[Cell]) -> Result<PresenceEvent, LedgerError> {
    let id = cell_text(row, 0)
        .filter(|id| !id.is_empty())
        .ok_or_else(invalid_row)?;
    let kind = cell_text(row, 1)
        .map(|raw| afk::parse_kind(&raw))
        .ok_or_else(invalid_row)?;
    let at_ns = cell_ns(row, 2)?;
    Ok(PresenceEvent {
        id,
        kind,
        at_ns,
        until_ns: cell_opt_ns(row, 3)?,
        note: cell_text(row, 4),
        quote: cell_text(row, 5),
        host: cell_text(row, 6),
        session: cell_text(row, 7),
        harness: cell_text(row, 8),
        prompt_sha256: cell_text(row, 9),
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

/// How far ahead of this machine's clock the newest state event may sit and
/// still floor a new stamp (NUC #8653): past it, the writer's clock is taken
/// to be the wrong one, the new event is stamped `now`, and a warning names it.
const SKEW_CAP_NS: i128 = 10 * 60 * 1_000_000_000;

/// A prior writer whose stamp is more than `SKEW_CAP_NS` ahead of now.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ClockAhead {
    host: Option<String>,
    ahead_ns: i128,
}

/// The stamp for a new event: `max(now, newest state event at_ns + 1)` over
/// the `prior` the caller already read. A machine whose clock runs behind a
/// prior writer's cannot stamp a `back` (or an `away`, or a `maybe_back`)
/// before that prior `away`: without the floor the later command folds as
/// older than the state it replaces and silently does nothing, while still
/// reporting success. A newest event more than `SKEW_CAP_NS` ahead is not
/// followed (it would push every later stamp forward): the stamp is `now` and
/// the offender is returned for a warning.
fn write_at_ns(prior: &[PresenceEvent], now_ns: i128) -> (i128, Option<ClockAhead>) {
    let newest_state = prior
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Away | EventKind::Back))
        .max_by_key(|e| e.at_ns);
    match newest_state {
        Some(newest) if newest.at_ns - now_ns > SKEW_CAP_NS => (
            now_ns,
            Some(ClockAhead {
                host: newest.host.clone(),
                ahead_ns: newest.at_ns - now_ns,
            }),
        ),
        Some(newest) => (now_ns.max(newest.at_ns + 1), None),
        None => (now_ns, None),
    }
}

/// Stamp a write, warning on stderr (never stdout: `status -f json` keeps its
/// exact shape) when the newest event's clock is too far ahead to follow.
fn stamp(prior: &[PresenceEvent]) -> Result<i128, LedgerError> {
    let (at_ns, ahead) = write_at_ns(prior, crate::remind_store::now_ns()?);
    if let Some(ahead) = ahead {
        eprintln!(
            "cort afk: warning: the newest presence event was written by {} with a clock {}s ahead of this machine; stamped with this machine's clock instead",
            ahead.host.as_deref().unwrap_or("an unnamed host"),
            ahead.ahead_ns / 1_000_000_000
        );
    }
    Ok(at_ns)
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
/// `OutcomeUnknown` with the id. `duplicate_is_success` is the `maybe_back`
/// dedupe (§4): an `INSERT OR IGNORE` that lands nothing because the
/// deterministic id is already there means another writer won the race —
/// the one allowed row exists, so the write has succeeded.
fn write_event(
    ledger: &Ledger,
    event: &PresenceEvent,
    duplicate_is_success: bool,
) -> Result<(), LedgerError> {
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
        Ok(result) if result.affected_row_count == 0 && duplicate_is_success => Ok(()),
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
    let at_ns = stamp(&prior)?;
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
    write_event(ledger, &event, false)?;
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
    let at_ns = stamp(&prior)?;
    let mut event = new_event(
        EventKind::Back,
        quote,
        at_ns,
        clean_session(session),
        harness.map(str::to_string),
    );
    event.quote = Some(quote.to_string());
    write_event(ledger, &event, false)?;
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

/// What a `maybe_back` call did. `PeriodOver`: the newest state event is no longer the away
/// the caller carried (the supervisor came back, or a new period began while the detached
/// child was delayed), so nothing was written and the new period's slot stays free.
#[derive(Clone, Debug)]
pub struct MaybeBackResult {
    pub status: Status,
    pub period_over: bool,
}

/// Record a `maybe_back` (§4, written by the hook): the prompt's sha256, never its text.
/// The caller carries the `away_id` its snapshot saw; the record lands only when the newest
/// state event in this same read is still that `away` — otherwise the period is over and
/// nothing is written. Once per AFK period: when the folded status already carries a
/// `maybe_back_at` for the current `away`, nothing is written and that status is returned;
/// a writer that raced that read is deduped in the database by the away-derived event id
/// (see `maybe_back_id`).
pub fn maybe_back_with(
    ledger: &Ledger,
    session: Option<&str>,
    harness: Option<&str>,
    prompt_sha256: &str,
    away_id: &str,
) -> Result<MaybeBackResult, LedgerError> {
    let (current, prior) = load(ledger).map_err(not_recorded)?;
    // The period travels with the child: only the away the caller saw may be recorded into.
    if current.away_id.as_deref() != Some(away_id) {
        return Ok(MaybeBackResult {
            status: current,
            period_over: true,
        });
    }
    if current.maybe_back_at.is_some() {
        return Ok(MaybeBackResult {
            status: current,
            period_over: false,
        });
    }
    // AFK implies the fold named the away, checked just above; without its id there is
    // nothing to dedupe against, so report the folded state rather than writing.
    let Some(away_id) = current.away_id.as_deref() else {
        return Ok(MaybeBackResult {
            status: current,
            period_over: true,
        });
    };
    let at_ns = stamp(&prior)?;
    let mut event = new_event(
        EventKind::MaybeBack,
        prompt_sha256,
        at_ns,
        clean_session(session),
        harness.map(str::to_string),
    );
    // §4 dedupe in the database: the id comes from the away alone, so a
    // concurrent writer's row — landed after this read, with another prompt
    // hash or clock — collides on INSERT OR IGNORE and affected 0 is success.
    event.id = afk::maybe_back_id(away_id);
    event.prompt_sha256 = Some(prompt_sha256.to_string());
    write_event(ledger, &event, true)?;
    let mut events = prior;
    events.push(event);
    Ok(MaybeBackResult {
        status: afk::fold(events, crate::remind_store::now_ns()?),
        period_over: false,
    })
}

pub fn maybe_back(
    session: Option<&str>,
    harness: Option<&str>,
    prompt_sha256: &str,
    away_id: &str,
) -> Result<MaybeBackResult, LedgerError> {
    maybe_back_with(&open_ledger()?, session, harness, prompt_sha256, away_id)
}

/// What a `back-dot` call did. `period_over`: the newest state event is no longer the away
/// the caller carried (already back, or a newer period began), so this call wrote no
/// `back` of its own — or, on the read-back, a new period began after this call's `back`
/// landed. `wrote`: this period's deterministic `back` row was not already in the read
/// the call started from.
#[derive(Clone, Debug)]
pub struct BackDotResult {
    pub status: Status,
    pub period_over: bool,
    pub wrote: bool,
}

/// Record the guarded `back` for a lone `.` prompt (#27, written by the hook's detached
/// child): the prompt's sha256 and the quote `.`, never any other text. Mirrors
/// [`maybe_back_with`]'s period guard: the record lands only when the newest state event
/// in this same read is still the carried `away` — a delayed child of a finished period
/// writes nothing and clears no new period. Once per AFK period across every machine:
/// the id comes from the `away` alone ([`afk::back_dot_id`]), so a concurrent writer's
/// row collides on `INSERT OR IGNORE` and affected 0 is success — one row. The write
/// is read back before success is reported: while the same period still reads AFK the
/// outcome is `OutcomeUnknown` for the deterministic id (retryable by id), never a
/// reported success.
pub fn back_for_period_with(
    ledger: &Ledger,
    session: Option<&str>,
    harness: Option<&str>,
    prompt_sha256: &str,
    away_id: &str,
) -> Result<BackDotResult, LedgerError> {
    let (current, prior) = load(ledger).map_err(not_recorded)?;
    if current.away_id.as_deref() != Some(away_id) {
        return Ok(BackDotResult {
            status: current,
            period_over: true,
            wrote: false,
        });
    }
    let at_ns = stamp(&prior)?;
    let mut event = new_event(
        EventKind::Back,
        ".",
        at_ns,
        clean_session(session),
        harness.map(str::to_string),
    );
    event.id = afk::back_dot_id(away_id);
    event.quote = Some(".".to_string());
    event.prompt_sha256 = Some(prompt_sha256.to_string());
    let already = prior.iter().any(|e| e.id == event.id);
    write_event(ledger, &event, true)?;
    // Read back before reporting success: a stamp that did not become the newest state
    // (a clock too far ahead to floor, say) must not read as a return. A newer `away`
    // in the read-back is a new period that began after this `back` landed, not a failure.
    let (after, _) = load(ledger).map_err(|error| match error {
        LedgerError::Remote(kind) => LedgerError::OutcomeUnknown {
            id: event.id.clone(),
            key: None,
            kind,
        },
        other => other,
    })?;
    if after.afk && after.away_id.as_deref() == Some(away_id) {
        return Err(LedgerError::OutcomeUnknown {
            id: event.id.clone(),
            key: None,
            kind: crate::remote::ErrorKind::Sql,
        });
    }
    Ok(BackDotResult {
        period_over: after.afk,
        status: after,
        wrote: !already,
    })
}

pub fn back_for_period(
    session: Option<&str>,
    harness: Option<&str>,
    prompt_sha256: &str,
    away_id: &str,
) -> Result<BackDotResult, LedgerError> {
    back_for_period_with(&open_ledger()?, session, harness, prompt_sha256, away_id)
}

#[cfg(test)]
mod stamp_tests {
    use super::*;

    fn state(kind: EventKind, at_ns: i128, host: &str) -> PresenceEvent {
        let mut e = new_event(kind, "q", at_ns, None, None);
        e.host = Some(host.to_string());
        e
    }

    #[test]
    fn a_prior_within_the_cap_floors_the_stamp() {
        let now = 1_000 * 1_000_000_000;
        let prior = [state(EventKind::Away, now + SKEW_CAP_NS, "fast")];
        assert_eq!(write_at_ns(&prior, now), (now + SKEW_CAP_NS + 1, None));
    }

    #[test]
    fn a_prior_past_the_cap_is_not_followed_and_names_its_host() {
        let now = 1_000 * 1_000_000_000;
        let prior = [
            state(EventKind::Back, now - 5, "slow"),
            state(EventKind::Away, now + SKEW_CAP_NS + 1, "fast"),
        ];
        assert_eq!(
            write_at_ns(&prior, now),
            (
                now,
                Some(ClockAhead {
                    host: Some("fast".to_string()),
                    ahead_ns: SKEW_CAP_NS + 1
                })
            )
        );
    }

    #[test]
    fn no_prior_state_stamps_now() {
        let prior = [state(EventKind::MaybeBack, 9_999, "x")];
        assert_eq!(write_at_ns(&prior, 5), (5, None));
    }
}
