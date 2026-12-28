//! Storage for `cort remind`: append-only reminder events in the ledger's Turso database.
//! Reads cover the project's alias component; writes go under the current project id and use
//! the ledger's checked-write rule (insert by id, read the id back when the response is lost).

use crate::memory_store::{
    execute_provisioned, outcome_unknown, pipeline_provisioned, project, Ledger, LedgerError,
    COMPONENT,
};
use crate::question;
use crate::question::Dedup;
use crate::remind::{
    self, check_not_past, classify, fold, kind_name, parse_on, resolve_prefix, validate_add,
    validate_note, validate_text, EventKind, Folded, Reminder, ReminderEvent, State,
};
use crate::remote::{Cell, Stmt};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const INSERT: &str = "INSERT OR IGNORE INTO project_reminders (project, id, body) VALUES (?, ?, ?)";
const FIND: &str = "SELECT 1 FROM project_reminders WHERE project = ? AND id = ?";
const EVENTS_REPORTED_ABOVE: usize = 2000;

pub struct AddArgs {
    pub text: String,
    pub on: String,
    /// `None`: the default of the kind of `on` (1 for a date, 0 for a timed one).
    pub lead: Option<u32>,
    pub blocks: Option<String>,
    pub harness: Option<String>,
    pub force: bool,
    /// Close this reminder as `superseded --by` the new one, in the same write.
    pub supersedes: Option<String>,
    /// The window to wake at the due instant, `<host>/<window>`.
    pub wake: Option<String>,
    /// Run every check and report the event that would be written; write nothing.
    pub dry_run: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListFilter {
    Open,
    Closed,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    Done,
    Moot,
    Duplicate,
    /// Replaced by a newer reminder (`--by`), issue #12: "done" claims the task happened and
    /// "moot" claims it stopped mattering, and a task re-filed as a newer reminder is neither.
    Superseded,
}

impl CloseReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Moot => "moot",
            Self::Duplicate => "duplicate",
            Self::Superseded => "superseded",
        }
    }
}

pub(crate) fn now_ns() -> Result<i128, LedgerError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| LedgerError::Message(format!("clock error: {e}")))?
        .as_nanos();
    i128::try_from(nanos).map_err(|_| LedgerError::Message("clock error: overflow".into()))
}

/// A read before a write: a failure there means nothing was written.
pub(crate) fn not_recorded(error: LedgerError) -> LedgerError {
    match error {
        LedgerError::Remote(kind) => LedgerError::NotRecorded { kind },
        other => other,
    }
}

/// Every reminder event of the component. The read carries no `CREATE`: when the server reports
/// a table missing (this one, or the alias table the component query reads) the tables are
/// created and the read repeated, so a fresh database answers with no events rather than an
/// error.
pub fn read_events_with(ledger: &Ledger, project: &str) -> Result<Vec<ReminderEvent>, LedgerError> {
    let sql = format!("SELECT project, body FROM project_reminders WHERE project IN ({COMPONENT})");
    let events_at = 0;
    let results = pipeline_provisioned(
        ledger.db(),
        &[Stmt::new(sql, vec![Cell::Text(project.into())])],
    )
    .map_err(|e| LedgerError::Remote(e.kind))?;
    let rows = &results
        .get(events_at)
        .ok_or_else(|| LedgerError::Message("missing remote reminder result".into()))?
        .rows;
    let mut events = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(Cell::Text(body)) = row.get(1) else {
            return Err(LedgerError::Message("invalid remote reminder row".into()));
        };
        let event = remind::parse_event(body)
            .map_err(|e| LedgerError::Message(format!("invalid remote reminder row: {e}")))?;
        events.push(event);
    }
    Ok(events)
}

/// The folded component, the event count, the fold's `now`, and the clock reading taken just
/// before the read was sent (the snapshot's `read_at`).
fn load(ledger: &Ledger, project: &str) -> Result<(Folded, usize, i128, i128), LedgerError> {
    let read_at = now_ns()?;
    let events = read_events_with(ledger, project)?;
    let total = events.len();
    let now = now_ns()?;
    Ok((fold(events, now), total, now, read_at))
}

/// What a successful read leaves for the prompt hook: the local reminder snapshot. Built from
/// the events of the reminders that are not closed, plus -- after a write was confirmed -- the
/// event it wrote. Every error is ignored: a snapshot problem never changes a command's output.
struct Snap<'a> {
    project: &'a str,
    read_at: i128,
    now: i128,
    events: Vec<ReminderEvent>,
    /// A dry run never settles a snapshot: no probe ever writes, locally either.
    dry_run: bool,
}

impl<'a> Snap<'a> {
    fn new(project: &'a str, folded: &Folded, read_at: i128, now: i128) -> Self {
        Snap {
            project,
            read_at,
            now,
            events: crate::remind_snapshot::snapshot_events(&folded.reminders),
            dry_run: false,
        }
    }

    fn probing(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    fn save(&self, written: Option<&ReminderEvent>) {
        self.save_many(written.map(std::slice::from_ref).unwrap_or(&[]))
    }

    fn save_many(&self, written: &[ReminderEvent]) {
        if self.dry_run {
            return;
        }
        // A confirmed write is stamped with the clock after the confirmation, not before the
        // read: otherwise a recall that started between this read and the write, and so never
        // saw the event, would look newer and could drop a close this machine just confirmed.
        let (events, read_at) = if written.is_empty() {
            (self.events.clone(), self.read_at)
        } else {
            let mut all = self.events.clone();
            all.extend(written.iter().cloned());
            (
                crate::remind_snapshot::snapshot_events(&fold(all, self.now).reminders),
                now_ns().unwrap_or(self.read_at),
            )
        };
        let snapshot = crate::remind_snapshot::Snapshot::new(self.project, read_at, events);
        let _ = crate::remind_snapshot::write_snapshot(&crate::data_dir::data_dir(), &snapshot);
    }

    /// Write `event`, then settle the snapshot: confirmed adds it, a refusal keeps the read's
    /// events, and an unknown outcome writes nothing. A `reference_moved` refusal (#34) instead
    /// re-settles from a fresh read: the read this snapshot was built from spanned a component
    /// another machine has since split, and saving it would keep surfacing reminders that left
    /// this project.
    fn write(&self, ledger: &Ledger, event: &ReminderEvent) -> Result<(), LedgerError> {
        let result = write_event(ledger, self.project, event);
        match &result {
            Ok(()) => self.save(Some(event)),
            Err(LedgerError::OutcomeUnknown { .. }) => {}
            Err(error) if is_reference_moved(error) => self.resave(ledger),
            Err(_) => self.save(None),
        }
        result
    }

    /// Write the add and its superseded close in one pipeline request, settling the
    /// snapshot from what actually landed. A close the guard refused because the project link
    /// changed (#34) settles the same way as a `reference_moved` refusal: the add is in the
    /// fresh read (it landed under this project), the far-side target is not.
    fn write_pair(
        &self,
        ledger: &Ledger,
        add: &ReminderEvent,
        close: &ReminderEvent,
    ) -> Result<PairWrite, LedgerError> {
        let result = write_pair_events(ledger, self.project, add, close);
        match &result {
            Ok(PairWrite::Written) => self.save_many(&[add.clone(), close.clone()]),
            Ok(PairWrite::AddedOnly {
                reference_moved: true,
            }) => self.resave(ledger),
            Ok(PairWrite::AddedOnly {
                reference_moved: false,
            })
            | Ok(PairWrite::AddedOnlyCloseUnknown) => self.save(Some(add)),
            Err(LedgerError::OutcomeUnknown { .. }) => {}
            Err(_) => self.save(None),
        }
        result
    }

    /// Settle the snapshot from a fresh read of the component as it now stands (#34): the
    /// events this snapshot was built from span the component as it was before another
    /// machine removed the project link. A failed read saves nothing -- a missing snapshot is
    /// repaired by the next successful read, a stale one keeps lying until then.
    fn resave(&self, ledger: &Ledger) {
        if self.dry_run {
            return;
        }
        let Ok(events) = read_events_with(ledger, self.project) else {
            return;
        };
        let now = now_ns().unwrap_or(self.now);
        let snapshot = crate::remind_snapshot::Snapshot::new(
            self.project,
            now,
            crate::remind_snapshot::snapshot_events(&fold(events, now).reminders),
        );
        let _ = crate::remind_snapshot::write_snapshot(&crate::data_dir::data_dir(), &snapshot);
    }
}

/// Whether an error is the #34 guard refusal: the project link changed under the command and
/// nothing was written.
fn is_reference_moved(error: &LedgerError) -> bool {
    matches!(error, LedgerError::Message(m) if m.starts_with("reference_moved"))
}

fn new_event(
    kind: EventKind,
    seed: &str,
    harness: Option<String>,
) -> Result<ReminderEvent, LedgerError> {
    let timestamp = now_ns()?;
    let machine = crate::usage::machine_id();
    let digest = crate::memory::hash(
        format!("{}\0{seed}\0{machine}\0{timestamp}", kind_name(kind)).as_bytes(),
    );
    Ok(ReminderEvent {
        id: digest[..16].to_string(),
        kind,
        reminder: None,
        text: None,
        blocks: None,
        lead: None,
        on: None,
        at: None,
        utc_offset: None,
        due_at: None,
        reason: None,
        of: None,
        by: None,
        note: None,
        retracts: None,
        retract_note: None,
        wake: None,
        recorded_at: timestamp.to_string(),
        recorded_machine: Some(machine.to_string()),
        recorded_machine_source: Some(crate::usage::machine_id_source().to_string()),
        harness,
    })
}

/// Every reminder-table row the event names: the reminder an event acts on (`reminder`), a
/// duplicate's kept reminder (`of`), a superseded close's newer reminder (`by`) and a
/// retracted note's event (`retracts`), deduplicated in declaration order. An add names
/// nothing and inserts unguarded.
fn named_ids(event: &ReminderEvent) -> Vec<&str> {
    fn push<'a>(named: &mut Vec<&'a str>, id: Option<&'a str>) {
        if let Some(id) = id {
            if !named.contains(&id) {
                named.push(id);
            }
        }
    }
    let mut named: Vec<&str> = Vec::new();
    push(&mut named, event.reminder.as_deref());
    push(&mut named, event.of.as_deref());
    push(&mut named, event.by.as_deref());
    push(&mut named, event.retracts.as_deref());
    named
}

/// The INSERT statement for `event` under `project`: the plain form for an event that names
/// nothing, and (#34) the guarded form for one that does — it inserts only while every guard
/// id still stands in the component of `project` (the `record --supersedes` rule), so a
/// project link another machine removed between the fold read and this INSERT refuses here
/// instead of landing beside rows it can no longer reach.
fn insert_sql(
    project: &str,
    event: &ReminderEvent,
    body: String,
    guard: Vec<&str>,
) -> (String, Vec<Cell>) {
    if guard.is_empty() {
        return (
            INSERT.to_string(),
            vec![
                Cell::Text(project.into()),
                Cell::Text(event.id.clone()),
                Cell::Text(body),
            ],
        );
    }
    let placeholders = vec!["?"; guard.len()].join(", ");
    let sql = format!("INSERT OR IGNORE INTO project_reminders (project, id, body) SELECT ?, ?, ? WHERE (SELECT COUNT(DISTINCT id) FROM project_reminders WHERE project IN ({COMPONENT}) AND id IN ({placeholders})) = {}", guard.len());
    let mut args = vec![
        Cell::Text(project.into()),
        Cell::Text(event.id.clone()),
        Cell::Text(body),
        Cell::Text(project.into()),
    ];
    args.extend(guard.iter().map(|id| Cell::Text((*id).into())));
    (sql, args)
}

/// Insert one event by id, guarded as [`insert_sql`] describes. Zero affected rows are told
/// apart by reading the event id back — the id already exists keeps its message, an absent id
/// is the `reference_moved` refusal — and a lost response is still settled by reading the id
/// back.
fn write_event(ledger: &Ledger, project: &str, event: &ReminderEvent) -> Result<(), LedgerError> {
    let body = serde_json::to_string(event).map_err(|e| LedgerError::Message(e.to_string()))?;
    let named = named_ids(event);
    let guarded = !named.is_empty();
    let (sql, args) = insert_sql(project, event, body, named);
    let already_exists = || {
        LedgerError::Message(format!(
            "reminder event {} already exists; nothing was written",
            event.id
        ))
    };
    match execute_provisioned(ledger.db(), &sql, args) {
        Ok(result) if result.affected_row_count == 1 => Ok(()),
        Ok(result) if result.affected_row_count == 0 => {
            if !guarded {
                return Err(already_exists());
            }
            match ledger.db().execute(
                FIND,
                vec![Cell::Text(project.into()), Cell::Text(event.id.clone())],
            ) {
                Ok(found) if !found.rows.is_empty() => Err(already_exists()),
                Ok(_) => Err(LedgerError::Message(format!(
                    "reference_moved: the project link changed while this command ran; reminder event {} names rows that are no longer in this project's component; nothing was written; run it again",
                    event.id
                ))),
                Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
            }
        }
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

/// What a paired add+close write landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairWrite {
    /// Both events are in the database.
    Written,
    /// The add landed but its superseded close did not: the older reminder is still
    /// open and the caller is told the exact command that closes it. `reference_moved`
    /// is set only when the close's guard refused it inside the answered pipeline (the
    /// zero count plus the absent id proved it, #34): the project link changed, so that
    /// command cannot resolve both ids until the link is back.
    AddedOnly { reference_moved: bool },
    /// The add landed and the close could not be read back: the older reminder may
    /// still be open (or may have been closed already), and the caller is told the
    /// exact command that closes it either way.
    AddedOnlyCloseUnknown,
}

/// The pair pipeline's INSERT for one event, guarded on every id it names (#34): the pipeline
/// runs the add first, so the close's guard already sees the add it names in `by`, and a
/// close whose add did not land -- a refused first statement, a server that ran only the
/// second -- is refused in its turn instead of closing the old reminder by a replacement
/// that does not exist.
fn insert_stmt(project: &str, event: &ReminderEvent) -> Result<Stmt, LedgerError> {
    let body = serde_json::to_string(event).map_err(|e| LedgerError::Message(e.to_string()))?;
    let (sql, args) = insert_sql(project, event, body, named_ids(event));
    Ok(Stmt::new(&sql, args))
}

/// Whether `id` is in the database. An unreadable answer is `OutcomeUnknown` for it,
/// the same settlement `write_event` makes for one event.
fn find_id(
    ledger: &Ledger,
    project: &str,
    id: &str,
    kind: crate::remote::ErrorKind,
) -> Result<bool, LedgerError> {
    match ledger.db().execute(
        FIND,
        vec![Cell::Text(project.into()), Cell::Text(id.into())],
    ) {
        Ok(found) => Ok(!found.rows.is_empty()),
        Err(_) => Err(LedgerError::OutcomeUnknown {
            id: id.to_string(),
            key: None,
            kind,
        }),
    }
}

/// Insert the add and the superseded close as two statements of one pipeline request.
/// A pipeline is not a transaction -- each statement runs on its own -- so any error
/// after the request was sent (an ordinary busy or constraint refusal of the second
/// statement included) settles by reading the ids back: the first statement may
/// already have landed. The add is read first, so a failed close read never loses a
/// landed add. Only reads that prove both ids absent answer `NotRecorded`.
fn write_pair_events(
    ledger: &Ledger,
    project: &str,
    add: &ReminderEvent,
    close: &ReminderEvent,
) -> Result<PairWrite, LedgerError> {
    let settle =
        |ledger: &Ledger, kind: crate::remote::ErrorKind| -> Result<PairWrite, LedgerError> {
            if !find_id(ledger, project, &add.id, kind)? {
                if find_id(ledger, project, &close.id, kind)? {
                    return Err(LedgerError::Message(format!(
                    "inconsistent pair write: add {} is missing but its superseded close {} landed",
                    add.id, close.id
                )));
                }
                return Err(LedgerError::NotRecorded { kind });
            }
            match find_id(ledger, project, &close.id, kind) {
                Ok(true) => Ok(PairWrite::Written),
                // A lost reply cannot confirm why the close is absent, so this AddedOnly
                // carries no reference_moved claim.
                Ok(false) => Ok(PairWrite::AddedOnly {
                    reference_moved: false,
                }),
                Err(_) => Ok(PairWrite::AddedOnlyCloseUnknown),
            }
        };
    let stmts = [insert_stmt(project, add)?, insert_stmt(project, close)?];
    match pipeline_provisioned(ledger.db(), &stmts) {
        Ok(results) if results.len() == 2 && results.iter().all(|r| r.affected_row_count == 1) => {
            Ok(PairWrite::Written)
        }
        Ok(results) => {
            // An insert that affected no row is an id collision — refuse by naming
            // the event, exactly as `write_event` does, rather than settling to
            // `Written` on the strength of the pre-existing row — or (#34) a guarded
            // close whose named rows left the component. The id read tells those
            // apart, and when it fails the zero count still proves the close is not
            // in the database: the pair stands as `AddedOnlyCloseUnknown`, never a
            // plain `AddedOnly` claiming to know why. Each statement ran on its own,
            // so the other one may have landed either way.
            for (event, result) in std::iter::zip([add, close], &results) {
                if result.affected_row_count == 0 {
                    if !named_ids(event).is_empty() {
                        match find_id(ledger, project, &event.id, crate::remote::ErrorKind::Sql) {
                            // The pre-existing row is the collision the message names.
                            Ok(true) => {}
                            // No row and a guard that can refuse: the guard refused it.
                            Ok(false) => {
                                return Ok(PairWrite::AddedOnly {
                                    reference_moved: true,
                                })
                            }
                            // The zero count already proves the close is not in the database;
                            // only why it is not stays unreadable.
                            Err(_) => return Ok(PairWrite::AddedOnlyCloseUnknown),
                        }
                    }
                    let written: Vec<&str> = std::iter::zip([add, close], &results)
                        .filter(|(_, r)| r.affected_row_count == 1)
                        .map(|(e, _)| e.id.as_str())
                        .collect();
                    let tail = if written.is_empty() {
                        String::new()
                    } else {
                        format!("; reminder event {} was written", written.join(", "))
                    };
                    return Err(LedgerError::Message(format!(
                        "reminder event {} already exists{tail}",
                        event.id
                    )));
                }
            }
            if results.iter().any(|r| r.affected_row_count != 1) {
                return Err(LedgerError::Message(
                    "insert affected more than one row".into(),
                ));
            }
            settle(ledger, crate::remote::ErrorKind::Sql)
        }
        // A request that never left wrote neither statement: nothing to read back.
        Err(error) if error.never_sent() => Err(LedgerError::NotRecorded { kind: error.kind }),
        Err(error) => settle(ledger, error.kind),
    }
}

/// The dry-run answer: the event(s) the real command would have written, nothing
/// written. `would_write` keeps the stored `kind`, unlike [`event_json`].
fn dry_payload(events: &[ReminderEvent]) -> Value {
    let values: Vec<Value> = events
        .iter()
        .map(|e| serde_json::to_value(e).unwrap_or_else(|_| json!({"id": e.id})))
        .collect();
    let would_write = if values.len() == 1 {
        values.into_iter().next().unwrap_or(Value::Null)
    } else {
        Value::Array(values)
    };
    json!({"dry_run": true, "would_write": would_write})
}

fn event_json(event: &ReminderEvent) -> Value {
    let mut value = serde_json::to_value(event).unwrap_or_else(|_| json!({"id": event.id}));
    if let Some(map) = value.as_object_mut() {
        map.remove("kind");
    }
    value
}

/// One reminder as it stands: the effective date (the newest defer before the close, else the
/// add) with its lead, the state and label at `now`, the current text (the newest `edit`
/// before the close, else the add's) and the latest unretracted note under it. With
/// `with_events` (one reminder, `list <id>`) the history follows: every event, each `edit`
/// carrying the `previous_text` it replaced, and `notes` numbering every note by the
/// position `note rm <id> <n>` takes, retracted ones flagged.
fn reminder_json(r: &Reminder, with_events: bool) -> Value {
    let mut value = json!({
        "id": r.add.id,
        "on": r.effective.on,
        "utc_offset": r.effective.utc_offset,
        "due_at": r.effective.due_at.to_string(),
        "state": r.state,
        "label": r.label,
        "text": r.text,
        "lead": r.lead,
        "last_activity": r.last_activity,
    });
    if let Some(note) = &r.latest_note {
        value["note"] = json!(note);
    }
    if let Some(at) = &r.effective.at {
        value["at"] = json!(at);
    }
    if let Some(blocks) = &r.add.blocks {
        value["blocks"] = json!(blocks);
    }
    if let Some(wake) = &r.wake {
        value["wake"] = json!(wake);
    }
    if let Some(days) = r.overdue_days {
        value["overdue_days"] = json!(days);
    }
    if let Some(close) = &r.close {
        value["close"] = event_json(close);
    }
    if with_events {
        // `previous_text` follows only the add and the edits before the close: a
        // text carried by any other event changes nothing, and neither does an
        // edit that lands after the close (the fold ignores it the same way).
        let mut current = r.add.text.clone().unwrap_or_default();
        let mut closed = false;
        let mut events = Vec::with_capacity(r.events.len());
        for e in &r.events {
            let mut shown = serde_json::to_value(e).unwrap_or(Value::Null);
            if e.kind == EventKind::Close {
                closed = true;
            }
            if e.kind == EventKind::Edit && !closed {
                if let Some(map) = shown.as_object_mut() {
                    map.insert("previous_text".into(), json!(current));
                }
                if let Some(t) = &e.text {
                    current = t.clone();
                }
            }
            events.push(shown);
        }
        value["events"] = Value::Array(events);
        value["notes"] = serde_json::to_value(&r.notes).unwrap_or(Value::Null);
    }
    value
}

/// `r` as it stands once `written` has landed: its events plus the new one, folded again, so
/// a reply reports the effective date and state after the write rather than before it.
fn after_write(r: &Reminder, written: &ReminderEvent, now: i128) -> Value {
    let mut events = Vec::with_capacity(r.events.len() + 2);
    events.push(r.add.clone());
    events.extend(r.events.iter().cloned());
    events.push(written.clone());
    match fold(events, now).reminders.into_iter().next() {
        Some(folded) => reminder_json(&folded, false),
        None => reminder_json(r, false),
    }
}

fn find<'a>(folded: &'a Folded, prefix: &str) -> Result<&'a Reminder, LedgerError> {
    let id = resolve_prefix(folded.reminders.iter().map(|r| r.add.id.as_str()), prefix)
        .map_err(|code| LedgerError::Message(format!("{code}: {prefix}")))?;
    folded
        .reminders
        .iter()
        .find(|r| r.add.id == id)
        .ok_or_else(|| LedgerError::Message(format!("remind_not_found: {prefix}")))
}

pub fn add(root: &Path, args: AddArgs) -> Result<Value, LedgerError> {
    add_with(root, args, &Ledger::open()?)
}

pub fn add_with(root: &Path, args: AddArgs, ledger: &Ledger) -> Result<Value, LedgerError> {
    validate_add(&args.text, args.blocks.as_deref(), args.lead)?;
    if let Some(wake) = &args.wake {
        remind::validate_wake(wake)?;
    }
    let due = parse_on(&args.on)?;
    let project = project(root)?;
    // Refused before any network round trip: a past date needs no read to answer.
    check_not_past(&due, now_ns()?)?;
    let (folded, _, now, read_at) = load(ledger, &project).map_err(not_recorded)?;
    let snap = Snap::new(&project, &folded, read_at, now).probing(args.dry_run);
    let by_id = |id: &String| folded.reminders.iter().find(|r| &r.add.id == id);
    // `--supersedes` is validated against the fold before anything is written: the
    // target must exist and still be open. A same-text, same-instant `exists` naming
    // only that target is a re-file of it, not a duplicate of something else.
    let superseded_id = match &args.supersedes {
        Some(prefix) => {
            let target = find(&folded, prefix).inspect_err(|_| snap.save(None))?;
            let target_id = target.add.id.clone();
            if let Some(close) = &target.close {
                snap.save(None);
                return Err(LedgerError::Message(format!(
                    "remind_closed: {target_id} is already closed ({})",
                    close.reason.as_deref().unwrap_or("-")
                )));
            }
            Some(target_id)
        }
        None => None,
    };
    let similar = match classify(&args.text, due.due_at, &folded.reminders) {
        Dedup::Exists(ids) if !args.force => {
            if superseded_id
                .as_ref()
                .is_none_or(|target| ids != vec![target.clone()])
            {
                snap.save(None);
                let earlier = by_id(ids.first().ok_or_else(|| {
                    LedgerError::Message("matched reminder is missing from the fold".into())
                })?)
                .ok_or_else(|| {
                    LedgerError::Message("matched reminder is missing from the fold".into())
                })?;
                let mut out = json!({
                    "outcome": "exists",
                    "reminder": reminder_json(earlier, false),
                });
                // Nothing is written on `exists`, so a window asked for here would be lost.
                if let Some(wake) = args
                    .wake
                    .as_ref()
                    .filter(|w| earlier.wake.as_ref() != Some(w))
                {
                    out["wake_command"] =
                        json!(format!("cort remind wake {} --to {wake}", earlier.add.id));
                }
                if args.dry_run {
                    out["dry_run"] = json!(true);
                    out["would_write"] = Value::Null;
                }
                return Ok(out);
            }
            Vec::new()
        }
        // `--force` writes past an exists without reporting one, as question does.
        Dedup::Exists(_) | Dedup::New => Vec::new(),
        Dedup::Similar(ids) => ids
            .into_iter()
            // The superseded target is closed by this very add, so it is not a
            // `similar` duplicate of the new reminder.
            .filter(|id| Some(id) != superseded_id.as_ref())
            .collect(),
    };
    let mut event = new_event(EventKind::Add, &args.text, args.harness.clone())?;
    event.text = Some(args.text.clone());
    event.blocks = args.blocks;
    event.wake = args.wake;
    event.lead = Some(args.lead.unwrap_or_else(|| due.default_lead()));
    event.on = Some(due.on.clone());
    event.at = due.at.clone();
    event.utc_offset = Some(due.utc_offset.clone());
    event.due_at = Some(due.due_at.to_string());
    let close_event = match &superseded_id {
        Some(target_id) => {
            let mut close = new_event(
                EventKind::Close,
                &format!("{target_id} superseded by"),
                args.harness.clone(),
            )?;
            close.reminder = Some(target_id.clone());
            close.reason = Some(CloseReason::Superseded.as_str().to_string());
            close.by = Some(event.id.clone());
            Some(close)
        }
        None => None,
    };
    let similar_json = |ids: &[String]| -> Vec<Value> {
        ids.iter()
            .filter_map(by_id)
            .map(|r| {
                let mut value = reminder_json(r, false);
                value["duplicate_command"] = json!(format!(
                    "cort remind close {} --reason duplicate --of {}",
                    event.id, r.add.id
                ));
                value
            })
            .collect()
    };
    if args.dry_run {
        let mut events = vec![event.clone()];
        events.extend(close_event.iter().cloned());
        let mut out = dry_payload(&events);
        let similar = similar_json(&similar);
        if !similar.is_empty() {
            out["similar"] = Value::Array(similar);
        }
        return Ok(out);
    }
    let reminder = fold(vec![event.clone()], now)
        .reminders
        .into_iter()
        .next()
        .map(|r| reminder_json(&r, false))
        .unwrap_or(Value::Null);
    let mut out = json!({"outcome": "added", "reminder": reminder});
    if let (Some(target_id), Some(close)) = (&superseded_id, &close_event) {
        out["superseded"] = json!(target_id);
        match snap.write_pair(ledger, &event, close)? {
            PairWrite::Written => {}
            PairWrite::AddedOnly {
                reference_moved: true,
            } => {
                // #34: the close's guard refused it because the project link changed, so
                // the closing command cannot resolve both ids until the link is back --
                // say that, not a bare retry that would refuse the same way.
                let command = format!(
                    "cort remind close {target_id} --reason superseded --by {}",
                    event.id
                );
                out["superseded_close_failed"] = json!(true);
                out["close_command"] = json!(command.clone());
                out["message"] = json!(format!(
                    "the project link changed while this command ran; the new reminder {} was added but {} is no longer in this project's component and stays open; the link is restored with cort memory alias add, and the closing command works once it is back: {command}",
                    event.id, target_id
                ));
            }
            PairWrite::AddedOnly {
                reference_moved: false,
            } => {
                let command = format!(
                    "cort remind close {target_id} --reason superseded --by {}",
                    event.id
                );
                out["superseded_close_failed"] = json!(true);
                out["close_command"] = json!(command);
                out["message"] = json!(format!(
                    "{} is still open; close it with: {command}",
                    target_id
                ));
            }
            PairWrite::AddedOnlyCloseUnknown => {
                let command = format!(
                    "cort remind close {target_id} --reason superseded --by {}",
                    event.id
                );
                out["superseded_close_failed"] = json!(true);
                out["superseded_close_unknown"] = json!(true);
                out["close_command"] = json!(command.clone());
                out["message"] = json!(format!(
                    "the new reminder {} was added, but whether {} was closed could not be read back; \
                     it may still be open; close it with: {command}",
                    event.id, target_id
                ));
            }
        }
    } else {
        snap.write(ledger, &event)?;
    }
    let similar = similar_json(&similar);
    if !similar.is_empty() {
        out["similar"] = Value::Array(similar);
    }
    Ok(out)
}

pub fn list(
    root: &Path,
    filter: ListFilter,
    id: Option<&str>,
    matching: Option<&str>,
) -> Result<Value, LedgerError> {
    list_with(root, filter, id, matching, &Ledger::open()?)
}

/// `id` shows one reminder with its event history whatever `filter` says; `matching` searches
/// every state, as `--match` is specified to.
pub fn list_with(
    root: &Path,
    filter: ListFilter,
    id: Option<&str>,
    matching: Option<&str>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    let project = project(root)?;
    let (folded, total, now, read_at) = load(ledger, &project)?;
    Snap::new(&project, &folded, read_at, now).save(None);
    let reminders: Vec<Value> = if let Some(prefix) = id {
        vec![reminder_json(find(&folded, prefix)?, true)]
    } else if let Some(matching) = matching {
        let wanted = question::terms(matching);
        if wanted.is_empty() {
            return Err(LedgerError::Message(format!(
                "remind_match_empty: no searchable term in {matching:?}"
            )));
        }
        let mut hits: Vec<(bool, Value)> = folded
            .reminders
            .iter()
            .filter_map(|r| {
                // The current text plus its unretracted notes: a retracted note is
                // hidden everywhere, the search haystack included.
                let mut hay = r.text.clone();
                for view in r.notes.iter().filter(|v| !v.retracted) {
                    hay.push(' ');
                    hay.push_str(&view.note);
                }
                let hay = hay.to_lowercase();
                let found = wanted.iter().filter(|t| question::occurs(&hay, t)).count();
                let all = found == wanted.len();
                (all || found * 2 >= wanted.len()).then(|| {
                    let mut value = reminder_json(r, false);
                    value["match"] = json!(if all { "all" } else { "partial" });
                    (all, value)
                })
            })
            .collect();
        // Stable: within each group the fold's due-at-ascending order holds.
        hits.sort_by_key(|(all, _)| !*all);
        hits.into_iter().map(|(_, value)| value).collect()
    } else {
        folded
            .reminders
            .iter()
            .filter(|r| match filter {
                ListFilter::Open => r.state != State::Closed,
                ListFilter::Closed => r.state == State::Closed,
                ListFilter::All => true,
            })
            .map(|r| reminder_json(r, false))
            .collect()
    };
    let mut out = json!({
        "project_id": project,
        "reminders": reminders,
    });
    if !folded.orphan_events.is_empty() {
        out["orphan_events"] = serde_json::to_value(&folded.orphan_events)
            .map_err(|e| LedgerError::Message(e.to_string()))?;
    }
    if total > EVENTS_REPORTED_ABOVE {
        out["events_total"] = json!(total);
    }
    Ok(out)
}

pub fn defer(
    root: &Path,
    id: &str,
    on: &str,
    note: Option<String>,
    harness: Option<String>,
    dry_run: bool,
) -> Result<Value, LedgerError> {
    defer_with(root, id, on, note, harness, dry_run, &Ledger::open()?)
}

pub fn defer_with(
    root: &Path,
    id: &str,
    on: &str,
    note: Option<String>,
    harness: Option<String>,
    dry_run: bool,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    if let Some(note) = note.as_deref() {
        validate_note(note)?;
    }
    let due = parse_on(on)?;
    let project = project(root)?;
    // Refused before any network round trip, exactly as `add`: a past date needs no read
    // to answer.
    check_not_past(&due, now_ns()?)?;
    let (folded, _, now, read_at) = load(ledger, &project).map_err(not_recorded)?;
    let snap = Snap::new(&project, &folded, read_at, now).probing(dry_run);
    let r = find(&folded, id).inspect_err(|_| snap.save(None))?;
    let rid = r.add.id.clone();
    if let Some(close) = &r.close {
        snap.save(None);
        return Err(LedgerError::Message(format!(
            "remind_closed: {rid} is already closed ({})",
            close.reason.as_deref().unwrap_or("-")
        )));
    }
    let mut event = new_event(EventKind::Defer, &format!("{rid}\0{on}"), harness)?;
    event.reminder = Some(rid);
    // The current lead, unless a date became a time or the other way round.
    event.lead = Some(if r.effective.at.is_some() == due.at.is_some() {
        r.lead
    } else {
        due.default_lead()
    });
    event.on = Some(due.on.clone());
    event.at = due.at.clone();
    event.utc_offset = Some(due.utc_offset.clone());
    event.due_at = Some(due.due_at.to_string());
    event.note = note;
    if dry_run {
        return Ok(dry_payload(&[event]));
    }
    snap.write(ledger, &event)?;
    Ok(json!({
        "outcome": "deferred",
        "reminder": after_write(r, &event, now),
    }))
}

/// One shell word for a completion command: single-quoted, embedded quotes escaped.
fn shell_word(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn ledger_error_text(error: &LedgerError) -> String {
    match error {
        LedgerError::Message(m) => m.clone(),
        LedgerError::Remote(kind) => format!("remote: {}", kind.as_str()),
        LedgerError::NotRecorded { kind } => format!("not recorded: {}", kind.as_str()),
        LedgerError::OutcomeUnknown { id, kind, .. } => {
            format!("outcome unknown: {id} ({})", kind.as_str())
        }
        LedgerError::Refused { code, message, .. } => format!("{code}: {message}"),
        other => format!("{other:?}"),
    }
}

/// Active memory entries for `key` in the project's ledger, oldest id first for a
/// stable listing (#29).
fn active_memory_ids(
    ledger: &Ledger,
    project: &str,
    key: &str,
) -> Result<Vec<String>, LedgerError> {
    let entries = ledger.read(project)?;
    let mut ids: Vec<String> = crate::memory::active_entries(&entries)
        .into_iter()
        .filter(|e| e.key == key)
        .map(|e| e.id.clone())
        .collect();
    ids.sort();
    Ok(ids)
}

/// Up to five keyword-overlap candidates for a reminder text over the project's
/// active memory entries (#29): entries sharing terms with the text, most shared
/// first (then newest, then id). Read-only.
fn memory_candidates(
    ledger: &Ledger,
    project: &str,
    text: &str,
) -> Result<Vec<Value>, LedgerError> {
    let entries = ledger.read(project)?;
    let wanted = crate::question::terms(text);
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let mut scored: Vec<(usize, String, Value)> = Vec::new();
    for entry in crate::memory::active_entries(&entries) {
        let hay = format!("{} {}", entry.key, entry.claim).to_lowercase();
        let matched: Vec<String> = wanted
            .iter()
            .filter(|t| crate::question::occurs(&hay, t))
            .cloned()
            .collect();
        if matched.is_empty() {
            continue;
        }
        scored.push((
            matched.len(),
            entry.recorded_at.clone(),
            json!({
                "id": entry.id,
                "key": entry.key,
                "claim": entry.claim,
                "matched_terms": matched,
            }),
        ));
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.cmp(&a.1))
            .then(a.2["id"].as_str().cmp(&b.2["id"].as_str()))
    });
    scored.truncate(5);
    Ok(scored.into_iter().map(|(_, _, v)| v).collect())
}

const CANDIDATES_NEXT: &str = "no memory was written; to resolve a candidate now run `cort memory record --key <key> --claim '<result>' --supersedes <id>`, or on a future close pass --memory <key>";

#[allow(clippy::too_many_arguments)]
pub fn close(
    root: &Path,
    id: &str,
    reason: CloseReason,
    of: Option<String>,
    by: Option<String>,
    note: Option<String>,
    harness: Option<String>,
    dry_run: bool,
    memory_key: Option<String>,
) -> Result<Value, LedgerError> {
    close_with(
        root,
        id,
        reason,
        of,
        by,
        note,
        harness,
        dry_run,
        &Ledger::open()?,
        memory_key,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn close_with(
    root: &Path,
    id: &str,
    reason: CloseReason,
    of: Option<String>,
    by: Option<String>,
    note: Option<String>,
    harness: Option<String>,
    dry_run: bool,
    ledger: &Ledger,
    memory_key: Option<String>,
) -> Result<Value, LedgerError> {
    if let Some(note) = note.as_deref() {
        validate_note(note)?;
    }
    // Refused before any read: the `--of`/`--by` shape is answerable from the arguments alone.
    // Only a duplicate's `--of` and a superseded close's `--by` prefixes need the fold to
    // resolve.
    let (of_prefix, by_prefix) = match (reason, of, by) {
        (CloseReason::Duplicate, None, _) => {
            return Err("remind_of_required: --reason duplicate needs --of <id>".into());
        }
        (CloseReason::Duplicate, Some(prefix), None) => (Some(prefix), None),
        (CloseReason::Duplicate, Some(_), _) => {
            return Err("remind_by_unexpected: --by is only for --reason superseded".into());
        }
        (_, Some(_), _) => {
            return Err("remind_of_unexpected: --of is only for --reason duplicate".into());
        }
        (CloseReason::Superseded, None, None) => {
            return Err("remind_by_required: --reason superseded needs --by <newer id>".into());
        }
        (CloseReason::Superseded, None, Some(prefix)) => (None, Some(prefix)),
        (_, None, Some(_)) => {
            return Err("remind_by_unexpected: --by is only for --reason superseded".into());
        }
        (_, None, None) => (None, None),
    };
    // #29: a `done` close must carry its result, and `--memory` belongs to `done`
    // alone. Both are answerable from the arguments, refused before any read/write.
    if reason == CloseReason::Done && note.as_deref().is_none_or(|n| n.trim().is_empty()) {
        return Err(LedgerError::Message(
            "remind_note_required: --reason done needs --note \"<result>\"".into(),
        ));
    }
    if memory_key.is_some() && reason != CloseReason::Done {
        return Err(LedgerError::Message(
            "remind_memory_unexpected: --memory is only for --reason done".into(),
        ));
    }
    let project = project(root)?;
    let (folded, _, now, read_at) = load(ledger, &project).map_err(not_recorded)?;
    let snap = Snap::new(&project, &folded, read_at, now).probing(dry_run);
    let r = find(&folded, id).inspect_err(|_| snap.save(None))?;
    let rid = r.add.id.clone();
    if let Some(close) = &r.close {
        snap.save(None);
        return Err(LedgerError::Message(format!(
            "remind_closed: {rid} is already closed ({})",
            close.reason.as_deref().unwrap_or("-")
        )));
    }
    let of = match of_prefix {
        Some(prefix) => {
            let other = find(&folded, &prefix).inspect_err(|_| snap.save(None))?;
            if other.add.id == rid {
                snap.save(None);
                return Err(LedgerError::Message(format!(
                    "remind_of_unexpected: {rid} cannot be a duplicate of itself"
                )));
            }
            Some(other.add.id.clone())
        }
        None => None,
    };
    // `--by` resolves exactly as `--of` does, and a reminder cannot supersede itself either.
    let by = match by_prefix {
        Some(prefix) => {
            let other = find(&folded, &prefix).inspect_err(|_| snap.save(None))?;
            if other.add.id == rid {
                snap.save(None);
                return Err(LedgerError::Message(format!(
                    "remind_by_unexpected: {rid} cannot be superseded by itself"
                )));
            }
            Some(other.add.id.clone())
        }
        None => None,
    };
    let note_text = note.clone();
    let mut event = new_event(EventKind::Close, &rid, harness)?;
    event.reminder = Some(rid.clone());
    event.reason = Some(reason.as_str().to_string());
    event.of = of;
    event.by = by;
    event.note = note;
    if dry_run {
        let mut out = dry_payload(&[event]);
        if reason == CloseReason::Done {
            match &memory_key {
                Some(key) => {
                    out["memory_key"] = json!(key);
                    out["would_record_memory"] = json!(true);
                    match active_memory_ids(ledger, &project, key) {
                        Ok(ids) => {
                            out["memory_active_ids"] = json!(ids);
                        }
                        Err(_) => {
                            out["memory_unchecked"] = json!(true);
                        }
                    }
                }
                None => match memory_candidates(ledger, &project, &r.text) {
                    Ok(candidates) => {
                        out["memory_candidates"] = Value::Array(candidates);
                        out["next"] = json!(CANDIDATES_NEXT);
                    }
                    Err(_) => {
                        out["memory_candidates_unchecked"] = json!(true);
                        out["next"] = json!(CANDIDATES_NEXT);
                    }
                },
            }
        }
        return Ok(out);
    }
    snap.write(ledger, &event)?;
    let mut out = json!({
        "outcome": "closed",
        "reminder": after_write(r, &event, now),
    });
    if reason == CloseReason::Done {
        let note = note_text.unwrap_or_default();
        match &memory_key {
            Some(key) => {
                out = close_memory_after(root, ledger, &project, key, &note, out)?;
            }
            None => match memory_candidates(ledger, &project, &r.text) {
                Ok(candidates) => {
                    out["memory_candidates"] = Value::Array(candidates);
                    out["next"] = json!(CANDIDATES_NEXT);
                }
                Err(_) => {
                    // A failed candidate read never fails the close (#29).
                    out["memory_candidates_unchecked"] = json!(true);
                    out["next"] = json!(CANDIDATES_NEXT);
                }
            },
        }
    }
    Ok(out)
}

/// After a `done` close has landed, write the result memory (#29): the close stands
/// whatever happens here; a failure is the named partial commit
/// `memory_record_failed` beside a ready-to-run completion command, exactly as
/// `record --tag`'s `memory_tag_not_recorded`. `OutcomeUnknown` is never swallowed:
/// it propagates, so the caller learns the memory write itself is unsettled.
fn close_memory_after(
    root: &Path,
    ledger: &Ledger,
    project_id: &str,
    key: &str,
    note: &str,
    mut out: Value,
) -> Result<Value, LedgerError> {
    let record_cmd = |supersedes: Option<&str>| -> String {
        match supersedes {
            Some(id) => format!(
                "cort memory record --key {} --claim {} --supersedes {}",
                shell_word(key),
                shell_word(note),
                id
            ),
            None => format!(
                "cort memory record --key {} --claim {}",
                shell_word(key),
                shell_word(note)
            ),
        }
    };
    let fail = |out: &mut Value, reason: String, command: String| {
        out["memory_record_failed"] = json!(true);
        out["memory_error"] = json!(reason);
        out["memory_command"] = json!(command.clone());
        out["message"] = json!(format!(
            "the reminder is closed, but the result memory was not recorded; finish it with: {command}"
        ));
    };
    match active_memory_ids(ledger, project_id, key) {
        Err(error) => {
            fail(&mut out, ledger_error_text(&error), record_cmd(None));
            Ok(out)
        }
        Ok(ids) => match ids.as_slice() {
            [] => {
                fail(
                    &mut out,
                    format!("no active memory entry has key {key}"),
                    record_cmd(None),
                );
                Ok(out)
            }
            [only] => {
                match crate::memory_store::record_result_with(root, key, note, only, ledger) {
                    Ok(entry) => {
                        out["memory_recorded"] = json!(true);
                        out["memory"] = crate::memory::entry_view(&entry);
                        out["superseded_memory"] = json!(only);
                        Ok(out)
                    }
                    Err(
                        error @ (LedgerError::OutcomeUnknown { .. }
                        | LedgerError::CommittedUnverified { .. }),
                    ) => {
                        // Never swallowed (#29): the caller must settle the memory
                        // outcome before re-running anything.
                        Err(error)
                    }
                    Err(error) => {
                        fail(&mut out, ledger_error_text(&error), record_cmd(Some(only)));
                        Ok(out)
                    }
                }
            }
            many => {
                let resolve_cmd = format!(
                    "cort memory resolve --key {} --claim {}{}",
                    shell_word(key),
                    shell_word(note),
                    many.iter()
                        .map(|id| format!(" --supersedes {id}"))
                        .collect::<String>()
                );
                out["memory_active_ids"] = json!(many);
                fail(
                    &mut out,
                    format!(
                        "conflicting active entries for key {key}: {}; repeat --supersedes for every active id via resolve",
                        many.join(", ")
                    ),
                    resolve_cmd,
                );
                Ok(out)
            }
        },
    }
}

pub fn edit(
    root: &Path,
    id: &str,
    text: &str,
    note: Option<String>,
    harness: Option<String>,
    dry_run: bool,
) -> Result<Value, LedgerError> {
    edit_with(root, id, text, note, harness, dry_run, &Ledger::open()?)
}

/// Correct a reminder's text. The fold's current text is the newest `edit` before the
/// close; the event history keeps every text it replaced (`previous_text` in
/// `list <id>`). Refused on a closed reminder, with the same bounds as `add --text`.
pub fn edit_with(
    root: &Path,
    id: &str,
    text: &str,
    note: Option<String>,
    harness: Option<String>,
    dry_run: bool,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    validate_text(text)?;
    if let Some(note) = note.as_deref() {
        validate_note(note)?;
    }
    let project = project(root)?;
    let (folded, _, now, read_at) = load(ledger, &project).map_err(not_recorded)?;
    let snap = Snap::new(&project, &folded, read_at, now).probing(dry_run);
    let r = find(&folded, id).inspect_err(|_| snap.save(None))?;
    let rid = r.add.id.clone();
    if let Some(close) = &r.close {
        snap.save(None);
        return Err(LedgerError::Message(format!(
            "remind_closed: {rid} is already closed ({})",
            close.reason.as_deref().unwrap_or("-")
        )));
    }
    let mut event = new_event(EventKind::Edit, &format!("{rid}\0{text}"), harness)?;
    event.reminder = Some(rid);
    event.text = Some(text.to_string());
    event.note = note;
    if dry_run {
        return Ok(dry_payload(&[event]));
    }
    snap.write(ledger, &event)?;
    Ok(json!({
        "outcome": "edited",
        "reminder": after_write(r, &event, now),
    }))
}

pub fn wake(
    root: &Path,
    id: &str,
    target: Option<&str>,
    harness: Option<String>,
    dry_run: bool,
) -> Result<Value, LedgerError> {
    wake_with(root, id, target, harness, dry_run, &Ledger::open()?)
}

/// Set (`Some`) or clear (`None`) the window to wake when the reminder is due. A target it
/// already has writes nothing (`unchanged`). Refused on a closed reminder.
pub fn wake_with(
    root: &Path,
    id: &str,
    target: Option<&str>,
    harness: Option<String>,
    dry_run: bool,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    if let Some(target) = target {
        remind::validate_wake(target)?;
    }
    let project = project(root)?;
    let (folded, _, now, read_at) = load(ledger, &project).map_err(not_recorded)?;
    let snap = Snap::new(&project, &folded, read_at, now).probing(dry_run);
    let r = find(&folded, id).inspect_err(|_| snap.save(None))?;
    let rid = r.add.id.clone();
    if let Some(close) = &r.close {
        snap.save(None);
        return Err(LedgerError::Message(format!(
            "remind_closed: {rid} is already closed ({})",
            close.reason.as_deref().unwrap_or("-")
        )));
    }
    if r.wake.as_deref() == target {
        snap.save(None);
        let mut out = json!({"outcome": "unchanged", "reminder": reminder_json(r, false)});
        if dry_run {
            out["dry_run"] = json!(true);
            out["would_write"] = Value::Null;
        }
        return Ok(out);
    }
    let mut event = new_event(
        EventKind::Wake,
        &format!("{rid}\0{}", target.unwrap_or("")),
        harness,
    )?;
    event.reminder = Some(rid);
    event.wake = target.map(str::to_string);
    if dry_run {
        return Ok(dry_payload(&[event]));
    }
    snap.write(ledger, &event)?;
    Ok(json!({
        "outcome": if target.is_some() { "wake_set" } else { "wake_cleared" },
        "reminder": after_write(r, &event, now),
    }))
}

pub fn note_rm(
    root: &Path,
    id: &str,
    n: u32,
    harness: Option<String>,
    dry_run: bool,
) -> Result<Value, LedgerError> {
    note_rm_with(root, id, n, harness, dry_run, &Ledger::open()?)
}

/// Retract one note by its 1-based position as `list <id>` numbers it (the numbering
/// counts retracted notes too, so a position never moves). Appends a `note_retract`
/// event naming the note's event and position; the fold then hides that note
/// everywhere. A missing note and an already retracted one are refused, and nothing
/// is written either way.
pub fn note_rm_with(
    root: &Path,
    id: &str,
    n: u32,
    harness: Option<String>,
    dry_run: bool,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    let project = project(root)?;
    let (folded, _, now, read_at) = load(ledger, &project).map_err(not_recorded)?;
    let snap = Snap::new(&project, &folded, read_at, now).probing(dry_run);
    let r = find(&folded, id).inspect_err(|_| snap.save(None))?;
    let rid = r.add.id.clone();
    let Some(view) = r.notes.iter().find(|v| v.n == n) else {
        snap.save(None);
        return Err(LedgerError::Message(format!(
            "remind_note_missing: {rid} has no note {n}"
        )));
    };
    if view.retracted {
        snap.save(None);
        return Err(LedgerError::Message(format!(
            "remind_note_retracted: note {n} of {rid} is already retracted"
        )));
    }
    let event_id = view.event_id.clone();
    let mut event = new_event(
        EventKind::NoteRetract,
        &format!("{rid}\0{event_id}\0{n}"),
        harness,
    )?;
    event.reminder = Some(rid);
    event.retracts = Some(event_id.clone());
    event.retract_note = Some(n);
    if dry_run {
        return Ok(dry_payload(&[event]));
    }
    snap.write(ledger, &event)?;
    Ok(json!({
        "outcome": "note_retracted",
        "reminder": after_write(r, &event, now),
        "retracted_note_n": n,
        "retracted_event_id": event_id,
    }))
}

/// One lean field: control characters (a tab or newline would split the row) become spaces,
/// and an empty value prints as `-`, because `read` collapses runs of tabs.
pub(crate) fn lean_field(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "-".to_string()
    } else {
        trimmed.to_string()
    }
}

fn lean_id8(value: &Value) -> String {
    let id: String = value["id"].as_str().unwrap_or("").chars().take(8).collect();
    lean_field(&id)
}

/// [`remind::on_text`] of a reminder's JSON, as one lean field.
fn lean_on(r: &Value) -> String {
    lean_field(&remind::on_text(
        r["on"].as_str().unwrap_or(""),
        r["at"].as_str(),
        r["utc_offset"].as_str().unwrap_or(""),
    ))
}

/// The one lean line of a dry run: `dry-run: <kind> <id> ...` for the event that would
/// have been written (for `add --supersedes`, both events: the add, then `supersedes
/// <old id>`), or `dry-run: exists <id> <on> <state>` when the add would have answered
/// `exists`. A `similar=` tail rides along exactly as on a real add.
fn render_lean_dry_run(payload: &Value) -> String {
    if payload["outcome"] == "exists" {
        let r = &payload["reminder"];
        return format!(
            "dry-run: exists {} {} {}\n",
            lean_field(r["id"].as_str().unwrap_or("")),
            lean_on(r),
            lean_field(r["state"].as_str().unwrap_or(""))
        );
    }
    if payload["outcome"] == "unchanged" {
        return format!(
            "dry-run: unchanged {}\n",
            lean_field(payload["reminder"]["id"].as_str().unwrap_or(""))
        );
    }
    let events: Vec<Value> = match &payload["would_write"] {
        Value::Array(list) => list.clone(),
        other => vec![other.clone()],
    };
    let mut parts: Vec<String> = Vec::new();
    for (i, event) in events.iter().enumerate() {
        let kind = lean_field(event["kind"].as_str().unwrap_or(""));
        let target = event["reminder"]
            .as_str()
            .or_else(|| event["id"].as_str())
            .unwrap_or("");
        if i == 0 {
            parts.push(kind);
            parts.push(lean_field(target));
            if event["kind"] == "close" {
                if let Some(reason) = event["reason"].as_str() {
                    parts.push(lean_field(reason));
                }
            }
            if event["kind"] == "note_retract" {
                parts.push(lean_field(&event["retract_note"].to_string()));
            }
        } else {
            // The second event of an `add --supersedes` pair is its close.
            parts.push("supersedes".to_string());
            parts.push(lean_field(target));
        }
    }
    let similar: Vec<String> = payload["similar"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(lean_id8)
        .collect();
    if !similar.is_empty() {
        parts.push(format!("similar={}", similar.join(",")));
    }
    format!("dry-run: {}\n", parts.join(" "))
}

/// `-f lean` for `cort remind <verb>`: `add` prints `added <id> <on> <utc_offset>` (plus
/// ` similar=<id8>,...` when similar reminders exist) or `exists <id> <on> <state>`; `defer`
/// prints `deferred <id> <on> <utc_offset>` (the offset is always shown so the agent can check
/// it against the user's zone); `close` prints `closed <id> <label>`, where the label is the
/// close reason plus the other reminder for a duplicate or superseded close
/// (`superseded by <id8>`); `edit` prints `edited <id> <on> <utc_offset>` like defer;
/// `wake` prints `wake_set <id> <host/window>`, `wake_cleared <id> -` or `unchanged ...`;
/// `note-rm` prints `note_retracted <id> <n>`; `list` and its alias `show` print one TSV
/// row per reminder (`<id8> <on> <state> <label> <text> <note|-> <blocks|->`, labels with
/// `_` for spaces, the note being the latest unretracted one). No field is ever empty.
/// `<on>` is the date, or `YYYY-MM-DDTHH:MM±HH:MM` for a timed reminder. A dry run prints
/// one `dry-run: <kind> <id> ...` line naming the event that would have been written.
pub fn render_lean(verb: &str, payload: &Value) -> String {
    if payload["dry_run"] == true {
        return render_lean_dry_run(payload);
    }
    let mut out = String::new();
    match verb {
        "add" if payload["outcome"] == "exists" => {
            let r = &payload["reminder"];
            out.push_str(&format!(
                "exists {} {} {}\n",
                lean_field(r["id"].as_str().unwrap_or("")),
                lean_on(r),
                lean_field(r["state"].as_str().unwrap_or(""))
            ));
            if let Some(command) = payload["wake_command"].as_str() {
                out.pop();
                out.push_str(&format!(" wake_command=\"{}\"\n", lean_field(command)));
            }
        }
        "add" | "defer" => {
            let r = &payload["reminder"];
            out.push_str(&format!(
                "{} {} {} {}",
                lean_field(payload["outcome"].as_str().unwrap_or("")),
                lean_field(r["id"].as_str().unwrap_or("")),
                lean_on(r),
                lean_field(r["utc_offset"].as_str().unwrap_or(""))
            ));
            let similar: Vec<String> = payload["similar"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(lean_id8)
                .collect();
            if !similar.is_empty() {
                out.push_str(&format!(" similar={}", similar.join(",")));
            }
            if let Some(old) = payload["superseded"].as_str() {
                if payload["superseded_close_failed"] == true {
                    out.push_str(&format!(
                        " close_failed={} close_command=\"{}\"",
                        lean_field(&old.chars().take(8).collect::<String>()),
                        lean_field(payload["close_command"].as_str().unwrap_or(""))
                    ));
                } else {
                    out.push_str(&format!(
                        " superseded={}",
                        lean_field(&old.chars().take(8).collect::<String>())
                    ));
                }
            }
            out.push('\n');
        }
        "edit" => {
            let r = &payload["reminder"];
            out.push_str(&format!(
                "edited {} {} {}\n",
                lean_field(r["id"].as_str().unwrap_or("")),
                lean_on(r),
                lean_field(r["utc_offset"].as_str().unwrap_or(""))
            ));
        }
        "wake" => {
            let r = &payload["reminder"];
            out.push_str(&format!(
                "{} {} {}\n",
                lean_field(payload["outcome"].as_str().unwrap_or("")),
                lean_field(r["id"].as_str().unwrap_or("")),
                lean_field(r["wake"].as_str().unwrap_or(""))
            ));
        }
        "note-rm" => {
            out.push_str(&format!(
                "note_retracted {} {}\n",
                lean_field(payload["reminder"]["id"].as_str().unwrap_or("")),
                lean_field(&payload["retracted_note_n"].to_string())
            ));
        }
        "close" => {
            // The label, not the bare reason: a duplicate and a superseded close name the
            // other reminder (`duplicate of <id8>`, `superseded by <id8>`) and the one line a
            // lean caller sees should say which. Falls back to the close reason when the
            // payload carries no folded label.
            let label = payload["reminder"]["label"]
                .as_str()
                .or_else(|| payload["reminder"]["close"]["reason"].as_str())
                .unwrap_or("");
            out.push_str(&format!(
                "closed {} {}\n",
                lean_field(payload["reminder"]["id"].as_str().unwrap_or("")),
                lean_field(label)
            ));
        }
        "list" | "show" => {
            for r in payload["reminders"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                let label = lean_field(r["label"].as_str().unwrap_or("")).replace(' ', "_");
                out.push_str(&format!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                    lean_id8(r),
                    lean_on(r),
                    lean_field(r["state"].as_str().unwrap_or("")),
                    label,
                    lean_field(r["text"].as_str().unwrap_or("")),
                    lean_field(r["note"].as_str().unwrap_or("")),
                    lean_field(r["blocks"].as_str().unwrap_or("")),
                ));
            }
        }
        _ => {
            out.push_str(&format!(
                "{} {}\n",
                lean_field(payload["outcome"].as_str().unwrap_or("")),
                lean_id8(&payload["reminder"])
            ));
        }
    }
    out
}
