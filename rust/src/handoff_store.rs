//! Storage for `cort snap`, `cort sleep` and `cort handoff`: append-only handoff events in
//! the ledger's Turso database. Reads cover the project's alias component; writes go under the
//! current project id and use the ledger's checked-write rule (insert by id, read the id back
//! when the response is lost).

use crate::handoff::{
    self, fold, resolve_item, EventKind, FoldedItem, HandoffEvent, HandoffItem, Handoffs,
    ItemState, SessionState,
};
use crate::memory_store::{
    execute_provisioned, outcome_unknown, pipeline_provisioned, project, Ledger, LedgerError,
    COMPONENT,
};
use crate::remote::{Cell, Stmt};
use serde_json::{json, Value};
use std::path::Path;

const INSERT: &str = "INSERT OR IGNORE INTO project_handoffs (project, id, body) VALUES (?, ?, ?)";
const FIND: &str = "SELECT 1 FROM project_handoffs WHERE project = ? AND id = ?";

pub struct SnapArgs {
    pub session: String,
    pub items: Vec<HandoffItem>,
    pub harness: Option<String>,
}

pub struct SleepArgs {
    pub session: String,
    pub items: Vec<HandoffItem>,
    pub harness: Option<String>,
}

pub(crate) fn read_stmt(project: &str) -> Stmt {
    let sql = format!("SELECT body FROM project_handoffs WHERE project IN ({COMPONENT})");
    Stmt::new(sql, vec![Cell::Text(project.into())])
}

pub(crate) fn parse_rows(rows: &[Vec<Cell>]) -> Result<Vec<HandoffEvent>, LedgerError> {
    let mut events = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(Cell::Text(body)) = row.first() else {
            return Err(LedgerError::Message("invalid remote handoff row".into()));
        };
        let event = handoff::parse_event(body)
            .map_err(|e| LedgerError::Message(format!("invalid remote handoff row: {e}")))?;
        events.push(event);
    }
    Ok(events)
}

/// Every handoff event of the component. The read carries no `CREATE`: when the server reports
/// a table missing, the tables are created and the read repeated, so a fresh database answers
/// with no events rather than an error.
pub fn read_events_with(ledger: &Ledger, project: &str) -> Result<Vec<HandoffEvent>, LedgerError> {
    let results = pipeline_provisioned(ledger.db(), &[read_stmt(project)])
        .map_err(|e| LedgerError::Remote(e.kind))?;
    let rows = &results
        .first()
        .ok_or_else(|| LedgerError::Message("missing remote handoff result".into()))?
        .rows;
    parse_rows(rows)
}

/// The events, the fold at `now`, and the clock reading taken after the read.
fn load(
    ledger: &Ledger,
    project: &str,
) -> Result<(Vec<HandoffEvent>, Handoffs, i128), LedgerError> {
    let events = read_events_with(ledger, project)?;
    let now = crate::remind_store::now_ns()?;
    let folded = fold(events.clone(), now);
    Ok((events, folded, now))
}

/// The clock half of the `--until` rule, for the CLI to refuse before it opens the ledger: a date
/// that has already ended is `handoff_until_past`.
pub fn check_until_not_past(items: &[HandoffItem]) -> Result<(), LedgerError> {
    handoff::validate_until_not_past(items, crate::remind_store::now_ns()?)?;
    Ok(())
}

/// A read before a write: a failure there means nothing was written.
fn not_recorded(error: LedgerError) -> LedgerError {
    match error {
        LedgerError::Remote(kind) => LedgerError::NotRecorded { kind },
        other => other,
    }
}

// Known limit, documented rather than coded (w4b round 3): two sleeps for one session can both
// land. `cort sleep` never checks for an earlier sleep, and `hook-sleep` checks and inserts in
// two steps, so a `cort sleep` and a `hook-sleep` (or two `cort sleep` runs) racing each write
// one. The id below hashes `kind`, the seed (role, session, item count), the machine and the
// nanosecond timestamp: with the same machine, seed and instant the second insert is an
// `INSERT OR IGNORE` no-op; any difference (another machine, another item count, another
// nanosecond) stores both, and the fold counts the items of each ("every sleep's items count"),
// so a handover can appear twice under different item ids. Nothing is lost and nothing is
// repaired; `cort handoff drop` closes a duplicate.
pub(crate) fn new_event(
    kind: EventKind,
    seed: &str,
    harness: Option<String>,
) -> Result<HandoffEvent, LedgerError> {
    let timestamp = crate::remind_store::now_ns()?;
    let machine = crate::usage::machine_id();
    let digest = crate::memory::hash(
        format!(
            "{}\0{seed}\0{machine}\0{timestamp}",
            handoff::kind_name(kind)
        )
        .as_bytes(),
    );
    Ok(HandoffEvent {
        id: digest[..16].to_string(),
        kind,
        role: None,
        session: None,
        host: None,
        items: None,
        item: None,
        seed_items: None,
        note: None,
        why: None,
        recorded_at: timestamp.to_string(),
        recorded_machine: Some(machine.to_string()),
        recorded_machine_source: Some(crate::usage::machine_id_source().to_string()),
        harness,
        seat: None,
        pane: None,
        handover: None,
        note_cleared: None,
        note_only: None,
    })
}

/// The stored body of an event. A `seed` event's db-form items go under `items` (§3.1) --
/// [`HandoffEvent::seed_items`] itself is never serialized under its own name.
fn event_body(event: &HandoffEvent) -> Result<String, LedgerError> {
    let mut value = serde_json::to_value(event).map_err(|e| LedgerError::Message(e.to_string()))?;
    if let Some(seed_items) = &event.seed_items {
        value["items"] =
            serde_json::to_value(seed_items).map_err(|e| LedgerError::Message(e.to_string()))?;
    }
    serde_json::to_string(&value).map_err(|e| LedgerError::Message(e.to_string()))
}

pub(crate) fn insert_stmt(project: &str, event: &HandoffEvent) -> Result<Stmt, LedgerError> {
    let body = event_body(event)?;
    Ok(Stmt::new(
        INSERT,
        vec![
            Cell::Text(project.into()),
            Cell::Text(event.id.clone()),
            Cell::Text(body),
        ],
    ))
}

pub(crate) fn find_stmt(project: &str, id: &str) -> Stmt {
    Stmt::new(
        FIND,
        vec![Cell::Text(project.into()), Cell::Text(id.into())],
    )
}

/// Insert one event by id. A lost response is settled by reading the id back: found means it
/// landed, absent means it did not, and an unreadable answer is `OutcomeUnknown` with the id.
fn write_event(ledger: &Ledger, project: &str, event: &HandoffEvent) -> Result<(), LedgerError> {
    let body = event_body(event)?;
    let args = vec![
        Cell::Text(project.into()),
        Cell::Text(event.id.clone()),
        Cell::Text(body),
    ];
    match execute_provisioned(ledger.db(), INSERT, args) {
        Ok(result) if result.affected_row_count == 1 => Ok(()),
        Ok(result) if result.affected_row_count == 0 => Err(LedgerError::Message(format!(
            "handoff event {} already exists; nothing was written",
            event.id
        ))),
        Ok(_) => Err(LedgerError::Message(
            "insert affected more than one row".into(),
        )),
        Err(error) if outcome_unknown(&error) => match ledger.db().execute(
            FIND,
            vec![Cell::Text(project.into()), Cell::Text(event.id.clone())],
        ) {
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

fn item_json(item: &crate::handoff::FoldedItem) -> Value {
    serde_json::to_value(item).unwrap_or_else(|_| json!({ "id": item.id }))
}

fn session_json(session: &SessionState) -> Value {
    serde_json::to_value(session).unwrap_or_else(|_| json!({ "session": session.session }))
}

/// This process's place (#41: the seat `<host>/<tmux session>` and the tmux pane), detected
/// once at the CLI edge and passed into every event write. The tmux lookup is the same
/// bounded `tmux display-message` call the board identity resolves with
/// ([`crate::project_candidates::tmux_target`], 500 ms in a release build), so no tmux, an
/// error or a timeout means no seat -- the detection can never fail a write. Tests never
/// call this: they inject a [`handoff::Place`] through the store's seams.
pub fn detect_place() -> handoff::Place {
    handoff::Place::detect(
        || std::env::var("TMUX_PANE").ok(),
        crate::project_candidates::tmux_target,
        crate::measure::host_name,
    )
}

/// The project's handoff events, in one read.
pub(crate) fn read_events(
    ledger: &Ledger,
    project: &str,
) -> Result<Vec<HandoffEvent>, LedgerError> {
    let results = pipeline_provisioned(ledger.db(), &[read_stmt(project)])
        .map_err(|e| LedgerError::Remote(e.kind))?;
    let result = results
        .first()
        .ok_or_else(|| LedgerError::Message("missing remote handoff result".into()))?;
    parse_rows(&result.rows)
}

pub(crate) fn build_session_event(
    kind: EventKind,
    session: &str,
    items: Vec<HandoffItem>,
    harness: Option<String>,
    place: &handoff::Place,
) -> Result<HandoffEvent, LedgerError> {
    let mut event = new_event(kind, &format!("{session}\0{}", items.len()), harness)?;
    event.role = Some(handoff::NO_ROLE.to_string());
    event.session = Some(session.to_string());
    event.host = Some(crate::measure::host_name());
    event.seat = place.seat.clone();
    event.pane = place.pane.clone();
    event.items = (!items.is_empty()).then_some(items);
    Ok(event)
}

/// A sleep event with the id and `recorded_at` an ended marker already carries (#41 A):
/// "build the sleep with exactly that id and time", so a re-send can never duplicate an
/// unknown write that did land. Everything else is [`build_session_event`]'s.
pub(crate) fn build_sleep_event_with(
    id: &str,
    recorded_at: &str,
    session: &str,
    items: Vec<HandoffItem>,
    harness: Option<String>,
    place: &handoff::Place,
) -> HandoffEvent {
    HandoffEvent {
        id: id.to_string(),
        kind: EventKind::Sleep,
        role: Some(handoff::NO_ROLE.to_string()),
        session: Some(session.to_string()),
        host: Some(crate::measure::host_name()),
        items: (!items.is_empty()).then_some(items),
        item: None,
        seed_items: None,
        note: None,
        why: None,
        recorded_at: recorded_at.to_string(),
        recorded_machine: Some(crate::usage::machine_id().to_string()),
        recorded_machine_source: Some(crate::usage::machine_id_source().to_string()),
        harness,
        seat: place.seat.clone(),
        pane: place.pane.clone(),
        handover: None,
        note_cleared: None,
        note_only: None,
    }
}

/// The id and `recorded_at` a non-headless `hook-sleep`'s marker and its sleep share (#41
/// A): generated once, before any network call, so the sleep exists as an event id the
/// moment the marker is written and a re-send replays exactly that id.
pub(crate) fn prepare_sleep_event(
    session: &str,
    harness: Option<String>,
) -> Result<(String, String), LedgerError> {
    let timestamp = crate::remind_store::now_ns()?;
    let machine = crate::usage::machine_id();
    let digest =
        crate::memory::hash(format!("sleep\0{session}\0ended\0{machine}\0{timestamp}").as_bytes());
    // The harness is not part of the id (the re-send may carry a different one than the
    // marker's own run); it is kept only on the marker.
    let _ = harness;
    Ok((digest[..16].to_string(), timestamp.to_string()))
}

/// A `seed` event: body `{session, role, items}` with the items in the db form
/// ([`SeedDbItem`]: kind, id, text, fire_at_ns -- never a path), plus the seed's `note` when
/// it carries one (#21 §2.2) -- never a path or a capture field. An empty seed (no items and
/// no note) is how a cleared seed is told to the fold.
pub(crate) fn build_seed_event(
    session: &str,
    seed: &crate::snap_seed::Seed,
    harness: Option<String>,
    place: &handoff::Place,
) -> Result<HandoffEvent, LedgerError> {
    let note_marker = seed
        .note
        .as_ref()
        .map_or_else(String::new, |note| note.written_at_ns.to_string());
    let mut event = new_event(
        EventKind::Seed,
        &format!("{session}\0seed\0{}\0{note_marker}", seed.items.len()),
        harness,
    )?;
    event.role = Some(handoff::NO_ROLE.to_string());
    event.session = Some(session.to_string());
    event.host = Some(crate::measure::host_name());
    event.seat = place.seat.clone();
    event.pane = place.pane.clone();
    event.seed_items = Some(
        seed.items
            .iter()
            .map(crate::handoff::SeedDbItem::from)
            .collect(),
    );
    event.note = seed.note.clone();
    Ok(event)
}

pub fn snap(root: &Path, args: SnapArgs) -> Result<Value, LedgerError> {
    snap_with(root, args, &Ledger::open()?, &handoff::Place::default())
}

pub fn snap_with(
    root: &Path,
    args: SnapArgs,
    ledger: &Ledger,
    place: &handoff::Place,
) -> Result<Value, LedgerError> {
    snap_for_with(root, &args.session, args.items, args.harness, ledger, place)
}

pub fn snap_for(
    root: &Path,
    session: &str,
    items: Vec<HandoffItem>,
    harness: Option<String>,
    place: &handoff::Place,
) -> Result<Value, LedgerError> {
    let session_norm = handoff::normalize_identity("session", session)?;
    handoff::validate_items(false, &items)?;
    check_until_not_past(&items)?;
    snap_for_with(root, &session_norm, items, harness, &Ledger::open()?, place)
}

pub fn snap_for_with(
    root: &Path,
    session: &str,
    items: Vec<HandoffItem>,
    harness: Option<String>,
    ledger: &Ledger,
    place: &handoff::Place,
) -> Result<Value, LedgerError> {
    let session = handoff::normalize_identity("session", session)?;
    handoff::validate_items(false, &items)?;
    check_until_not_past(&items)?;
    let project = project(root)?;
    let mut events = read_events(ledger, &project).map_err(not_recorded)?;
    let now = crate::remind_store::now_ns()?;
    let mut event = new_event(
        EventKind::Snap,
        &format!("{session}\0{}", items.len()),
        harness,
    )?;
    event.role = Some(handoff::NO_ROLE.to_string());
    event.session = Some(session.clone());
    event.host = Some(crate::measure::host_name());
    event.seat = place.seat.clone();
    event.pane = place.pane.clone();
    event.items = (!items.is_empty()).then(|| items.clone());
    write_event(ledger, &project, &event)?;
    // Fold again with the written event, so the reply reports the effective snap (its own
    // items, or the previous snap's it carried forward) rather than the pre-write state.
    events.push(event.clone());
    let folded = fold(events, now);
    let effective = handoff::continuation(&folded, &session);
    let mut out = json!({
        "outcome": "snapped",
        "event": event.id,
        "items_written": items.len(),
        "session": session,
        "effective": effective,
    });
    if let Some(items) = event.items.as_ref() {
        out["open_after"] = json!(items
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                folded.items.iter().any(|item| {
                    item.id == handoff::item_id(&event.id, *index) && item.state == ItemState::Open
                })
            })
            .count());
    }
    Ok(out)
}

pub fn sleep(root: &Path, args: SleepArgs) -> Result<Value, LedgerError> {
    sleep_with(root, args, &Ledger::open()?, &handoff::Place::default())
}

pub fn sleep_with(
    root: &Path,
    args: SleepArgs,
    ledger: &Ledger,
    place: &handoff::Place,
) -> Result<Value, LedgerError> {
    sleep_for_with(root, &args.session, args.items, args.harness, ledger, place)
}

pub fn sleep_for(
    root: &Path,
    session: &str,
    items: Vec<HandoffItem>,
    harness: Option<String>,
    place: &handoff::Place,
) -> Result<Value, LedgerError> {
    let session_norm = handoff::normalize_identity("session", session)?;
    handoff::validate_items(true, &items)?;
    check_until_not_past(&items)?;
    sleep_for_with(root, &session_norm, items, harness, &Ledger::open()?, place)
}

pub fn sleep_for_with(
    root: &Path,
    session: &str,
    items: Vec<HandoffItem>,
    harness: Option<String>,
    ledger: &Ledger,
    place: &handoff::Place,
) -> Result<Value, LedgerError> {
    let session = handoff::normalize_identity("session", session)?;
    handoff::validate_items(true, &items)?;
    check_until_not_past(&items)?;
    let project = project(root)?;
    let mut events = read_events(ledger, &project).map_err(not_recorded)?;
    let now = crate::remind_store::now_ns()?;
    let mut event = new_event(
        EventKind::Sleep,
        &format!("{session}\0{}", items.len()),
        harness.clone(),
    )?;
    event.role = Some(handoff::NO_ROLE.to_string());
    event.session = Some(session.clone());
    event.host = Some(crate::measure::host_name());
    event.seat = place.seat.clone();
    event.pane = place.pane.clone();
    event.items = (!items.is_empty()).then(|| items.clone());
    event.handover = Some(handoff::HANDOVER_MANUAL.to_string());
    write_event(ledger, &project, &event)?;
    // The items as they now stand: which of them stayed open for the next session.
    events.push(event.clone());
    let folded = fold(events, now);
    let items_json: Vec<Value> = folded
        .items
        .iter()
        .filter(|item| {
            item.id
                .rsplit_once(':')
                .is_some_and(|(event_id, _)| event_id == event.id)
        })
        .map(item_json)
        .collect();
    Ok(json!({
        "outcome": "slept",
        "event": event.id,
        "items_written": items.len(),
        "session": session,
        "items": items_json,
    }))
}

/// `cort handoff list`: open items by default, everything with `all`, one role with `role`.
pub fn list(root: &Path, role: Option<&str>, all: bool) -> Result<Value, LedgerError> {
    list_with(root, role, all, &Ledger::open()?)
}

pub fn list_with(
    root: &Path,
    role: Option<&str>,
    all: bool,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    let project = project(root)?;
    let (_, folded, _) = load(ledger, &project)?;
    let items: Vec<Value> = folded
        .items
        .iter()
        .filter(|item| role.is_none_or(|role| item.role == role))
        .filter(|item| all || item.state == ItemState::Open)
        .map(item_json)
        .collect();
    let sessions: Vec<Value> = folded
        .sessions
        .iter()
        .filter(|session| role.is_none_or(|role| session.role.as_deref() == Some(role)))
        .map(session_json)
        .collect();
    let mut out = json!({
        "project_id": project,
        "items": items,
        "sessions": sessions,
    });
    if !folded.orphan_events.is_empty() {
        out["orphan_events"] = serde_json::to_value(&folded.orphan_events)
            .map_err(|e| LedgerError::Message(e.to_string()))?;
    }
    if !folded.unknown_events.is_empty() {
        out["unknown_events"] = serde_json::to_value(&folded.unknown_events)
            .map_err(|e| LedgerError::Message(e.to_string()))?;
    }
    Ok(out)
}

/// `cort handoff note`: at most this many sessions in one call.
pub const MAX_NOTE_SESSIONS: usize = 50;

/// `cort handoff note`: the current note of each named session, whatever project it was written
/// in. For a reader on another machine (claudecat #58): it reads the shared database only, in one
/// request, and writes nothing there. The wait ends at `timeout` even while a name is still being
/// resolved.
pub fn notes(sessions: &[String], timeout: std::time::Duration) -> Result<Value, LedgerError> {
    let sessions = sessions.to_vec();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let read = Ledger::open_with_timeout(timeout).and_then(|l| notes_with(&sessions, &l));
        let _ = tx.send(read);
    });
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err(LedgerError::Remote(crate::remote::ErrorKind::Timeout))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(LedgerError::Message("the note read stopped early".into()))
        }
    }
}

/// A session's events are folded together across projects: its note, a clear and its end may be
/// stored under different ones. A failed read, a missing table or a seed that does not decode is
/// an error, never `found: false`. A plain pipeline, so a missing table is not created either.
pub fn notes_with(sessions: &[String], ledger: &Ledger) -> Result<Value, LedgerError> {
    let marks = vec!["?"; sessions.len()].join(",");
    let sql = format!(
        "SELECT body FROM project_handoffs WHERE json_extract(body, '$.session') IN ({marks})"
    );
    let args = sessions.iter().cloned().map(Cell::Text).collect();
    let results = ledger
        .db()
        .pipeline(&[Stmt::new(sql, args)])
        .map_err(|e| LedgerError::Remote(e.kind))?;
    let rows = &results
        .first()
        .ok_or_else(|| LedgerError::Message("missing remote handoff result".into()))?
        .rows;
    let events = parse_rows(rows)?;
    for (row, event) in rows.iter().zip(&events) {
        // `parse_event` reads a seed it cannot decode as unknown, and the fold skips it: here
        // that would show an older note, or none, as the current one.
        let Some(Cell::Text(body)) = row.first() else {
            continue;
        };
        let is_seed = serde_json::from_str::<Value>(body)
            .is_ok_and(|value| value.get("kind").and_then(Value::as_str) == Some("seed"));
        if is_seed && event.kind == EventKind::Unknown {
            return Err(LedgerError::Message(format!(
                "invalid remote handoff row: seed {} does not decode",
                event.id
            )));
        }
    }
    let now = crate::remind_store::now_ns()?;
    let folded = fold(events, now);
    let notes: Vec<Value> = sessions
        .iter()
        .map(|session| {
            let note = handoff::current_seed(&folded, session).and_then(|seed| seed.note);
            match note {
                Some(note) => json!({
                    "session": session,
                    "found": true,
                    "written_at": crate::afk::rfc3339(i128::from(note.written_at_ns)),
                    "doing": note.doing,
                    "next": note.next,
                    "waiting": note.waiting,
                }),
                None => json!({"session": session, "found": false}),
            }
        })
        .collect();
    Ok(json!({"read_at": crate::afk::rfc3339(now), "notes": notes}))
}

/// Why an item cannot be adopted or dropped: its state, and who closed it when a session did.
fn closed_message(item: &FoldedItem) -> String {
    let who = match item.state {
        ItemState::Adopted => item.adopted_by.as_deref(),
        ItemState::Dropped => item.dropped_by.as_deref(),
        _ => None,
    }
    .map(|session| format!(" by {session}"))
    .unwrap_or_default();
    format!(
        "handoff_item_closed: {} is {}{who}",
        item.id,
        item.state.as_str()
    )
}

/// The re-read after a write failed: the event is in the database, but whether it won cannot
/// be said. Never reported as a plain failure -- nothing is unwritten.
fn unverified(error: LedgerError, verb: &str, event: &str) -> LedgerError {
    let reason = match error {
        LedgerError::Remote(kind) => kind.as_str().to_string(),
        LedgerError::Message(message) => message,
        other => format!("{other:?}"),
    };
    LedgerError::Message(format!(
        "handoff_{verb}_unverified: event {event} was written but the re-read failed ({reason}); run `cort handoff list --all` to see whether it took effect"
    ))
}

/// The item as the fold stands after the write, read back from the database.
fn reread_item(
    ledger: &Ledger,
    project: &str,
    verb: &str,
    event: &str,
    id: &str,
) -> Result<FoldedItem, LedgerError> {
    let (_, folded, _) = load(ledger, project).map_err(|e| unverified(e, verb, event))?;
    folded
        .items
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| {
            LedgerError::Message(format!("handoff_not_found: {id} vanished after the write"))
        })
}

/// Close an open item by taking it over for `session`. `raw` is `<event id prefix>:<n>`.
pub fn adopt(
    root: &Path,
    raw: &str,
    session: &str,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    adopt_with(root, raw, session, harness, &Ledger::open()?)
}

/// Adopt, then read the fold back: the first adopt wins, so when another session's adopt landed
/// between this one's read and write the answer is `handoff_adopt_lost` naming the winner (this
/// adopt's event stays; the fold already reports it as a conflict on the item).
pub fn adopt_with(
    root: &Path,
    raw: &str,
    session: &str,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    let session = handoff::normalize_identity("session", session)?;
    let project = project(root)?;
    let (_, folded, _) = load(ledger, &project).map_err(not_recorded)?;
    let item = resolve_item(&folded, raw).map_err(LedgerError::Message)?;
    if item.state != ItemState::Open {
        return Err(LedgerError::Message(closed_message(item)));
    }
    let id = item.id.clone();
    let mut event = new_event(EventKind::Adopt, &format!("{id}\0{session}"), harness)?;
    event.session = Some(session.clone());
    event.item = Some(id.clone());
    write_event(ledger, &project, &event)?;
    let after = reread_item(ledger, &project, "adopt", &event.id, &id)?;
    match (after.state, after.adopted_by.as_deref()) {
        (ItemState::Adopted, Some(winner)) if winner == session => {}
        (ItemState::Adopted, winner) => {
            return Err(LedgerError::Message(format!(
                "handoff_adopt_lost: {id} was adopted first by {}",
                winner.unwrap_or("another session")
            )))
        }
        _ => return Err(LedgerError::Message(closed_message(&after))),
    }
    Ok(json!({ "outcome": "adopted", "item": item_json(&after) }))
}

/// Close an open item without taking it. `raw` is `<event id prefix>:<n>`.
pub fn drop_item(
    root: &Path,
    raw: &str,
    why: Option<String>,
    session: Option<String>,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    drop_with(root, raw, why, session, harness, &Ledger::open()?)
}

pub fn drop_with(
    root: &Path,
    raw: &str,
    why: Option<String>,
    session: Option<String>,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    if let Some(why) = why.as_deref() {
        handoff::validate_why(why)?;
    }
    let session = match session {
        Some(session) => Some(handoff::normalize_identity("session", &session)?),
        None => None,
    };
    let project = project(root)?;
    let (_, folded, _) = load(ledger, &project).map_err(not_recorded)?;
    let item = resolve_item(&folded, raw).map_err(LedgerError::Message)?;
    if item.state != ItemState::Open {
        return Err(LedgerError::Message(closed_message(item)));
    }
    let id = item.id.clone();
    let mut event = new_event(
        EventKind::Drop,
        &format!("{id}\0{}", why.clone().unwrap_or_default()),
        harness,
    )?;
    event.session = session;
    event.item = Some(id.clone());
    event.why = why;
    write_event(ledger, &project, &event)?;
    let after = reread_item(ledger, &project, "drop", &event.id, &id)?;
    if after.state != ItemState::Dropped {
        return Err(LedgerError::Message(closed_message(&after)));
    }
    Ok(json!({ "outcome": "dropped", "item": item_json(&after) }))
}

/// One lean field: control characters become spaces and an empty value prints as `-`
/// (remind's rule -- `read` collapses runs of tabs).
fn lean_field(s: &str) -> String {
    crate::remind_store::lean_field(s)
}

/// `<event id>:<n>` as lean shows it: the first 8 characters of the event id, then `:n`.
fn lean_item_id(id: &str) -> String {
    match id.split_once(':') {
        Some((event, index)) => lean_field(&format!(
            "{}:{index}",
            event.chars().take(8).collect::<String>()
        )),
        None => lean_field(id),
    }
}

/// `-f lean` for the handoff verbs: `snap` prints `snapped <event id> items=N
/// carried_from=<event id>` (the `carried_from` only when the snap carried items forward; the
/// full event id, because the items are addressed as `<event id>:<n>`); `sleep` prints
/// `slept <event id> items=N open=M`; `list` one TSV row per item
/// (`<id8:n> <state> <role> <session8> <text>`, the state column showing the sleep's word for
/// an open item that has one); `adopt`/`drop` print `adopted|dropped <id8:n>`. No field is
/// ever empty and no field is ever the item's probe.
pub fn render_lean(verb: &str, payload: &Value) -> String {
    let mut out = String::new();
    match verb {
        "snap" => {
            out.push_str(&format!(
                "snapped {} items={}",
                lean_field(payload["event"].as_str().unwrap_or("")),
                payload["items_written"].as_u64().unwrap_or(0)
            ));
            if let Some(carried) = payload["effective"]["carried_from"].as_str() {
                out.push_str(&format!(" carried_from={carried}"));
            }
            out.push('\n');
        }
        "sleep" => {
            let open = payload["items"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter(|item| item["state"] == "open")
                .count();
            out.push_str(&format!(
                "slept {} items={} open={open}\n",
                lean_field(payload["event"].as_str().unwrap_or("")),
                payload["items_written"].as_u64().unwrap_or(0)
            ));
        }
        "note" => {
            for note in payload["notes"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                let session = lean_field(note["session"].as_str().unwrap_or(""));
                if note["found"] != true {
                    out.push_str(&format!("{session}\tno_note\n"));
                    continue;
                }
                let written = note["written_at"].as_str().unwrap_or("");
                out.push_str(&format!("{session}\twritten {written}\n"));
                for key in ["doing", "next"] {
                    if let Some(text) = note[key].as_str() {
                        out.push_str(&format!("{key}: {}\n", lean_field(text)));
                    }
                }
                for text in note["waiting"].as_array().into_iter().flatten() {
                    let text = text.as_str().unwrap_or("");
                    out.push_str(&format!("waiting: {}\n", lean_field(text)));
                }
            }
        }
        "list" => {
            for item in payload["items"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                let state = match (
                    item["state"].as_str().unwrap_or(""),
                    item["status"].as_str(),
                ) {
                    ("open", Some(status)) => status,
                    (state, _) => state,
                };
                out.push_str(&format!(
                    "{}\t{}\t{}\t{}\t{}\n",
                    lean_item_id(item["id"].as_str().unwrap_or("")),
                    lean_field(state),
                    lean_field(item["role"].as_str().unwrap_or("")),
                    lean_field(
                        &item["session"]
                            .as_str()
                            .unwrap_or("")
                            .chars()
                            .take(8)
                            .collect::<String>()
                    ),
                    lean_field(item["text"].as_str().unwrap_or("")),
                ));
            }
        }
        "adopt" | "drop" => {
            out.push_str(&format!(
                "{} {}\n",
                payload["outcome"].as_str().unwrap_or(""),
                lean_item_id(payload["item"]["id"].as_str().unwrap_or(""))
            ));
        }
        _ => out.push_str(&format!(
            "{}\n",
            lean_field(payload["outcome"].as_str().unwrap_or(""))
        )),
    }
    out
}
