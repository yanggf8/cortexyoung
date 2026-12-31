//! Write verbs of the memory lifecycle (issue #11, phase 1a; wrong-marking and `--project`
//! binding from phase 2c t1; the cited `use` verb from phase 2c t2): `archive`,
//! `restore`, `mark-wrong`, `use` and the per-project switch.
//! Each reads the ledger and the lifecycle rows in one pipeline, folds them
//! at the current time, checks the transition, and writes one event under the bound project id
//! (the caller's by default, a stored id verbatim under `--project`, the global namespace under
//! `--scope global`) with the ledger's checked-write rule (insert by id, read the id back when
//! the response is lost). Every refusal starts with its code word and names the next step;
//! nothing is written on any of them.

use crate::memory::{active_entries, MemoryEntry, MemoryLedger};
use crate::memory_lifecycle::{
    active_successor, allowed, fold, kind_name, stamp, Kind, LifecycleEvent, LifecycleView, State,
};
use crate::memory_store::{
    execute_provisioned, outcome_unknown, project, resolve_one, Ledger, LedgerError, COMPONENT,
};
use crate::memory_tiers::mentions_user;
use crate::remind_store::{lean_field, not_recorded, now_ns};
use crate::remote::Cell;
use serde_json::{json, Value};
use std::path::Path;

const INSERT: &str =
    "INSERT OR IGNORE INTO project_memory_lifecycle (project, id, body) VALUES (?, ?, ?)";
const FIND: &str = "SELECT 1 FROM project_memory_lifecycle WHERE project = ? AND id = ?";
const MAX_QUOTE: usize = 600;
const MAX_NOTE: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Archive,
    Restore,
    Wrong,
}

impl Verb {
    fn kind(self) -> Kind {
        match self {
            Self::Archive => Kind::Archive,
            Self::Restore => Kind::Restore,
            Self::Wrong => Kind::Wrong,
        }
    }

    fn outcome(self) -> &'static str {
        match self {
            Self::Archive => "archived",
            Self::Restore => "restored",
            Self::Wrong => "marked_wrong",
        }
    }

    /// `archive` releases a user-mentioning entry only with evidence; `mark-wrong`
    /// demands evidence for every entry, on its own arm in `act_inner`.
    fn releases(self) -> bool {
        self == Self::Archive
    }

    /// The refusal code a bad `--superseded-by` target carries for this verb.
    fn successor_code(self) -> &'static str {
        if self == Self::Wrong {
            "memory_wrong_needs_evidence"
        } else {
            "memory_archive_needs_release"
        }
    }
}

/// Which namespace a lifecycle verb binds (2c §6.5): the caller's project by default, a stored
/// project id verbatim under `--project`, or the global namespace under `--scope global` (sugar
/// for `--project <GLOBAL_PROJECT>`). The stored id is never re-digested.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    pub project: Option<String>,
    pub global: bool,
}

impl Scope {
    /// The bound namespace when it was named explicitly and validly: the usage row's project.
    pub fn project_id(&self) -> Option<String> {
        match (&self.project, self.global) {
            (Some(p), false) if is_stored_project(p) => Some(p.clone()),
            (None, true) => Some(crate::memory_store::global_project().to_string()),
            _ => None,
        }
    }
}

fn is_stored_project(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `--project` > `--scope global` > `project(root)`. Both flags together, or a malformed
/// `--project` digest, are refused from the arguments alone, before any round trip.
fn resolve_scope(root: &Path, scope: &Scope) -> Result<String, LedgerError> {
    if scope.project.is_some() && scope.global {
        return Err(refuse(
            "memory_scope_conflict",
            "--project and --scope global name the same binding two ways; pass one, not both; nothing was written",
            json!({"project": scope.project.clone().unwrap_or_default()}),
        ));
    }
    if let Some(p) = &scope.project {
        if !is_stored_project(p) {
            return Err(refuse(
                "memory_project_invalid",
                format!(
                    "--project {p:?} is not a stored project id (64 lowercase hex characters, as `cort memory status` prints in project_ids); nothing was written"
                ),
                json!({"project": p}),
            ));
        }
        return Ok(p.clone());
    }
    if scope.global {
        return Ok(crate::memory_store::global_project().to_string());
    }
    Ok(project(root)?)
}

/// What lets `archive`/`drop` retire an entry that mentions the user, and what `mark-wrong`
/// demands of every entry: a newer entry that covers it, or the user's own words (for
/// mark-wrong, the contradicting evidence). At most one of the two.
#[derive(Clone, Debug, Default)]
pub struct Release {
    pub superseded_by: Option<String>,
    pub quote: Option<String>,
}

struct Loaded {
    data: MemoryLedger,
    events: Vec<LifecycleEvent>,
    unreadable: usize,
    now: i128,
    view: LifecycleView,
    /// Entry id → the stored project of its winning row (2c §2.3 threading): the `use` verb
    /// keys its row by the entry's own project, which the merged ledger alone no longer knows.
    projects: std::collections::HashMap<String, String>,
}

fn load(ledger: &Ledger, project: &str) -> Result<Loaded, LedgerError> {
    let (data, rows, projects) = ledger
        .read_with_lifecycle_and_projects(project)
        .map_err(not_recorded)?;
    let now = now_ns()?;
    let view = fold(&data, rows.events.clone(), rows.unreadable);
    Ok(Loaded {
        data,
        events: rows.events,
        unreadable: rows.unreadable,
        now,
        view,
        projects,
    })
}

fn refuse(code: &'static str, message: impl Into<String>, detail: Value) -> LedgerError {
    LedgerError::Refused {
        code,
        message: message.into(),
        detail,
    }
}

fn check_note(note: Option<&str>) -> Result<(), LedgerError> {
    match note {
        Some(n) if n.len() > MAX_NOTE => Err(refuse(
            "memory_note_invalid",
            format!("--note is {} bytes; the limit is {MAX_NOTE}", n.len()),
            json!({"bytes": n.len(), "limit": MAX_NOTE}),
        )),
        _ => Ok(()),
    }
}

/// A quote needs at least one letter, digit or CJK character: a run of punctuation, spaces or
/// zero-width characters is blank.
fn check_quote(quote: Option<&str>) -> Result<(), LedgerError> {
    match quote {
        Some(q) if !q.chars().any(char::is_alphanumeric) => Err(refuse(
            "memory_quote_invalid",
            "--quote is empty or has no word in it; pass the user's own words",
            json!({"bytes": q.len()}),
        )),
        Some(q) if q.len() > MAX_QUOTE => Err(refuse(
            "memory_quote_invalid",
            format!(
                "--quote is {} bytes; the limit is {MAX_QUOTE}; quote the part that releases the entry",
                q.len()
            ),
            json!({"bytes": q.len(), "limit": MAX_QUOTE}),
        )),
        _ => Ok(()),
    }
}

pub(crate) fn off_error(global: bool) -> LedgerError {
    // #20 §5.1: a tier verb bound to the global namespace names the `--scope global` switch
    // command — the bare form would switch the caller's project, not the namespace it bound.
    let message = if global {
        "the global namespace's lifecycle is not switched on; nothing was written; run `cort memory lifecycle on --scope global` first"
    } else {
        "this project's lifecycle is not switched on; nothing was written; run `cort memory lifecycle on` first"
    };
    refuse("memory_lifecycle_off", message, json!({}))
}

/// A new event; its id digests `kind \0 entry \0 machine \0 recorded_at`.
fn new_event(
    kind: Kind,
    entry: Option<&str>,
    recorded_at: i128,
    harness: Option<String>,
) -> LifecycleEvent {
    let machine = crate::usage::machine_id();
    let input = format!(
        "{}\0{}\0{machine}\0{recorded_at}",
        kind_name(kind),
        entry.unwrap_or("")
    );
    let digest = crate::memory::hash(input.as_bytes());
    LifecycleEvent {
        id: digest[..16].to_string(),
        kind,
        entry: entry.map(str::to_string),
        superseded_by: None,
        quote: None,
        note: None,
        recorded_at: recorded_at.to_string(),
        recorded_machine: Some(machine.to_string()),
        recorded_machine_source: Some(crate::usage::machine_id_source().to_string()),
        harness,
    }
}

/// Every ledger entry the event names: the entry it acts on (`entry`) and the entry covering a
/// release (`superseded_by`), deduplicated in declaration order. An event naming nothing (the enable switch) inserts unguarded.
fn named_ids(event: &LifecycleEvent) -> Vec<&str> {
    fn push<'a>(named: &mut Vec<&'a str>, id: Option<&'a str>) {
        if let Some(id) = id {
            if !named.contains(&id) {
                named.push(id);
            }
        }
    }
    let mut named: Vec<&str> = Vec::new();
    push(&mut named, event.entry.as_deref());
    push(&mut named, event.superseded_by.as_deref());
    named
}

/// Insert one event by id. An event that names entries (#34) inserts only while every named
/// entry still stands in the component of the namespace it is written to, checked inside the
/// same statement over `project_memory` (the `record --supersedes` rule): a project link
/// another machine removed between the fold read and this INSERT refuses here instead of
/// landing beside entries it can no longer reach. Zero affected rows are told apart by
/// reading the event id back — the id already exists keeps its refusal, an absent id is the
/// `reference_moved` refusal — and a lost response is still settled by reading the id back.
fn write_event(ledger: &Ledger, project: &str, event: &LifecycleEvent) -> Result<(), LedgerError> {
    let body = serde_json::to_string(event).map_err(|e| LedgerError::Message(e.to_string()))?;
    let named = named_ids(event);
    let (sql, args) = if named.is_empty() {
        (
            INSERT.to_string(),
            vec![
                Cell::Text(project.into()),
                Cell::Text(event.id.clone()),
                Cell::Text(body),
            ],
        )
    } else {
        let placeholders = vec!["?"; named.len()].join(", ");
        let sql = format!("INSERT OR IGNORE INTO project_memory_lifecycle (project, id, body) SELECT ?, ?, ? WHERE (SELECT COUNT(DISTINCT id) FROM project_memory WHERE project IN ({COMPONENT}) AND id IN ({placeholders})) = {}", named.len());
        let mut args = vec![
            Cell::Text(project.into()),
            Cell::Text(event.id.clone()),
            Cell::Text(body),
            Cell::Text(project.into()),
        ];
        args.extend(named.iter().map(|id| Cell::Text((*id).into())));
        (sql, args)
    };
    let already_exists = || {
        refuse(
            "memory_event_exists",
            format!(
                "lifecycle event {} already exists; nothing was written",
                event.id
            ),
            json!({"id": event.id}),
        )
    };
    match execute_provisioned(ledger.db(), &sql, args) {
        Ok(result) if result.affected_row_count == 1 => Ok(()),
        Ok(result) if result.affected_row_count == 0 => {
            if named.is_empty() {
                return Err(already_exists());
            }
            match ledger.db().execute(
                FIND,
                vec![Cell::Text(project.into()), Cell::Text(event.id.clone())],
            ) {
                Ok(found) if !found.rows.is_empty() => Err(already_exists()),
                Ok(_) => Err(refuse(
                    "reference_moved",
                    format!(
                        "the project link changed while this command ran; lifecycle event {} names entries that are no longer in the bound namespace's component; nothing was written; run it again",
                        event.id
                    ),
                    json!({
                        "id": event.id,
                        "entry": event.entry,
                        "named": named,
                    }),
                )),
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
                // The entry the event acts on (none for the switch): the CLI names it.
                key: event.entry.clone(),
                kind: error.kind,
            }),
        },
        Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
    }
}

fn with_unreadable(mut out: Value, unreadable: usize) -> Value {
    if unreadable > 0 {
        out["lifecycle_unreadable"] = json!(unreadable);
        out["lifecycle_hint"] = json!(crate::memory::LIFECYCLE_UNREADABLE_HINT);
    }
    out
}

/// The entry as the fold leaves it once `written` has landed.
fn entry_after(loaded: &Loaded, entry: &MemoryEntry, written: &LifecycleEvent) -> Value {
    let mut events = loaded.events.clone();
    events.push(written.clone());
    let view = fold(&loaded.data, events, loaded.unreadable);
    let mut out = json!({"id": entry.id, "key": entry.key});
    if let Some(s) = view.entries.get(&entry.id) {
        out["state"] = json!(s.state.as_str());
    }
    out
}

/// The allowed-transition refusal of the tier verbs.
fn allowed_or_refuse(entry: &MemoryEntry, state: State, kind: Kind) -> Result<(), LedgerError> {
    if allowed(state).contains(&kind) {
        return Ok(());
    }
    // The fold's table also holds `drop`, which stored events still carry but no verb writes: a
    // refusal names only the commands that exist.
    let verbs: Vec<&str> = allowed(state)
        .iter()
        .filter_map(|k| match k {
            Kind::Archive => Some("archive"),
            Kind::Restore => Some("restore"),
            Kind::Wrong => Some("mark-wrong"),
            _ => None,
        })
        .collect();
    Err(refuse(
        "memory_lifecycle_not_allowed",
        format!(
            "{} cannot {} from state={}; allowed: {}",
            entry.id,
            kind_name(kind),
            state.as_str(),
            verbs.join(", ")
        ),
        json!({"id": entry.id, "state": state.as_str(), "allowed": verbs}),
    ))
}

/// The entry named by `id` (a full id or unique hex prefix over all ledger entries), or why it
/// cannot be acted on.
fn find_active<'a>(data: &'a MemoryLedger, id: &str) -> Result<&'a MemoryEntry, LedgerError> {
    let full = resolve_one(data, id)?;
    if let Some(entry) = active_entries(data).into_iter().find(|e| e.id == full) {
        return Ok(entry);
    }
    let successor = active_successor(data, &full);
    let named = successor
        .as_deref()
        .unwrap_or("an entry the ledger no longer lists");
    Err(refuse(
        "memory_entry_superseded",
        format!("{full} was superseded by {named}; act on {named} instead"),
        json!({"id": full, "successor": successor}),
    ))
}

/// A `--superseded-by` target: another entry that is active and not hidden. Returns its full id.
/// `code`, `hint` and `hidden_why` are the calling verb's own refusal voice (archive's release
/// guard vs mark-wrong's mandatory evidence), so a mark-wrong refusal never names archive's code.
fn check_successor(
    loaded: &Loaded,
    entry: &MemoryEntry,
    raw: &str,
    code: &'static str,
    hint: &str,
    hidden_why: &str,
) -> Result<String, LedgerError> {
    let target = resolve_one(&loaded.data, raw)?;
    let needs = |why: String| {
        refuse(
            code,
            format!("--superseded-by {target} {why}; {hint}"),
            json!({"id": entry.id, "superseded_by": target}),
        )
    };
    if target == entry.id {
        return Err(needs("is the entry itself".into()));
    }
    if !active_entries(&loaded.data).iter().any(|e| e.id == target) {
        return Err(needs("is itself superseded".into()));
    }
    if loaded.view.state_of(&target).is_some_and(State::is_hidden) {
        return Err(needs(hidden_why.into()));
    }
    Ok(target)
}

pub fn act(
    root: &Path,
    verb: Verb,
    id: &str,
    release: Release,
    note: Option<String>,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    act_scoped(root, verb, id, release, note, harness, Scope::default())
}

pub fn act_scoped(
    root: &Path,
    verb: Verb,
    id: &str,
    release: Release,
    note: Option<String>,
    harness: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    act_inner(
        root,
        &Ledger::open()?,
        verb,
        id,
        release,
        note,
        harness,
        scope,
    )
}

pub fn act_with(
    root: &Path,
    ledger: &Ledger,
    verb: Verb,
    id: &str,
    release: Release,
    note: Option<String>,
) -> Result<Value, LedgerError> {
    act_with_scope(root, ledger, verb, id, release, note, Scope::default())
}

pub fn act_with_scope(
    root: &Path,
    ledger: &Ledger,
    verb: Verb,
    id: &str,
    release: Release,
    note: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    act_inner(root, ledger, verb, id, release, note, None, scope)
}

#[allow(clippy::too_many_arguments)]
fn act_inner(
    root: &Path,
    ledger: &Ledger,
    verb: Verb,
    id: &str,
    release: Release,
    note: Option<String>,
    harness: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    // Answerable from the arguments alone: refused before any network round trip.
    check_note(note.as_deref())?;
    check_quote(release.quote.as_deref())?;
    if verb == Verb::Wrong {
        // Mark-wrong's evidence is mandatory for every entry (2c §6.1) and decidable here,
        // apart from the mentions-user release guard below.
        if release.superseded_by.is_some() && release.quote.is_some() {
            return Err(refuse(
                "memory_wrong_needs_evidence",
                "pass --superseded-by or --quote, not both; nothing was written",
                json!({}),
            ));
        }
        if release.superseded_by.is_none() && release.quote.is_none() {
            return Err(refuse(
                "memory_wrong_needs_evidence",
                "mark-wrong needs evidence: pass --quote '<the user's correcting words, or the contradicting text>' or --superseded-by <id of the entry that replaces it>; nothing was written",
                json!({}),
            ));
        }
    } else if !verb.releases() && (release.superseded_by.is_some() || release.quote.is_some()) {
        return Err(refuse(
            "memory_release_unexpected",
            "--superseded-by and --quote belong to archive and mark-wrong",
            json!({}),
        ));
    }
    if verb != Verb::Wrong && release.superseded_by.is_some() && release.quote.is_some() {
        return Err(refuse(
            "memory_archive_needs_release",
            "pass --superseded-by or --quote, not both",
            json!({}),
        ));
    }
    let project = resolve_scope(root, &scope)?;
    let loaded = load(ledger, &project)?;
    if !loaded.view.enabled {
        let global =
            scope.global || scope.project.as_deref() == Some(crate::memory_store::global_project());
        return Err(off_error(global));
    }
    let entry = find_active(&loaded.data, id)?;
    let state = loaded
        .view
        .state_of(&entry.id)
        .ok_or_else(|| LedgerError::Message(format!("{} has no lifecycle state", entry.id)))?;
    let kind = verb.kind();
    let already_wrong = verb == Verb::Wrong && state == State::Wrong;
    if !already_wrong {
        allowed_or_refuse(entry, state, kind)?;
    }
    let superseded_by = match release.superseded_by.as_deref() {
        Some(raw) => Some(check_successor(
            &loaded,
            entry,
            raw,
            verb.successor_code(),
            if verb == Verb::Wrong {
                "name an active entry that covers it, or pass --quote with the evidence it is wrong"
            } else {
                "name an active entry that covers it, or pass --quote with the user's words"
            },
            if verb == Verb::Wrong {
                "is archived, dropped or wrong"
            } else {
                "is archived or dropped"
            },
        )?),
        None => None,
    };
    if already_wrong {
        // Nothing to write: the entry already stands wrong (the switch's unchanged precedent).
        let out = json!({
            "outcome": "unchanged",
            "entry": {"id": entry.id, "key": entry.key, "state": State::Wrong.as_str()},
        });
        return Ok(with_unreadable(out, loaded.unreadable));
    }
    if verb.releases()
        && superseded_by.is_none()
        && release.quote.is_none()
        && mentions_user(&entry.key, &entry.claim)
    {
        return Err(refuse(
            "memory_archive_needs_release",
            format!(
                "{} mentions the user; pass --superseded-by <id of the entry that replaces it> or --quote '<the user's words>'",
                entry.id
            ),
            json!({"id": entry.id}),
        ));
    }
    let at = stamp(loaded.now, &loaded.events, Some(&entry.id));
    let mut event = new_event(kind, Some(&entry.id), at, harness);
    event.superseded_by = superseded_by;
    event.quote = release.quote;
    event.note = note;
    write_event(ledger, &project, &event)?;
    let out = json!({
        "outcome": verb.outcome(),
        "entry": entry_after(&loaded, entry, &event),
        "event": serde_json::to_value(&event).unwrap_or(Value::Null),
    });
    Ok(with_unreadable(out, loaded.unreadable))
}

/// `cort memory use <id>`: the agent asserts it relied on this entry in real work, and today's
/// `use` row is that assertion's record (2c §2.2's cited channel). Unlike `hit` rows the write
/// is the verb's whole purpose, so failures are reported normally, under the checked-write rule.
pub fn use_entry(root: &Path, id: &str, scope: Scope) -> Result<Value, LedgerError> {
    use_with(root, &Ledger::open()?, id, scope)
}

pub fn use_with(
    root: &Path,
    ledger: &Ledger,
    id: &str,
    scope: Scope,
) -> Result<Value, LedgerError> {
    use_inner(root, ledger, id, scope)
}

fn use_inner(root: &Path, ledger: &Ledger, id: &str, scope: Scope) -> Result<Value, LedgerError> {
    // The namespace binding is §6.5's, exactly as on mark-wrong (`resolve_scope` is the one
    // place that resolution lives): `--project` > `--scope global` > the caller's project,
    // with both-flags and malformed-digest refusals before any round trip.
    let project = resolve_scope(root, &scope)?;
    let loaded = load(ledger, &project)?;
    // Full id or unique ≥8-hex prefix, over the bound component's ledger (`resolve_one` names
    // unknown and ambiguous ids); a superseded id is refused naming its successor, so the
    // trail never credits an entry the agent did not cite (2c §2.3).
    let entry = find_active(&loaded.data, id)?;
    // A hidden entry (archived, dropped or wrong) accepts no new trail: a pruned entry must
    // not buy its way back with use rows. On a lifecycle-off project there is no fold state
    // (`state_of` is `None`) and nothing is hidden — lifecycle on/off is irrelevant to this
    // write (2c §2.3), so no `off_error` here.
    let state = loaded.view.state_of(&entry.id);
    if let Some(state) = state.filter(|s| s.is_hidden()) {
        return Err(refuse(
            "memory_entry_hidden",
            format!(
                "{} is {} (hidden); restore it first, then record the use; nothing was written",
                entry.id,
                state.as_str()
            ),
            json!({"id": entry.id, "state": state.as_str()}),
        ));
    }
    // The row lands under the entry's own stored project (§1/D5): an alias sibling's id when
    // the entry lives under the sibling, `GLOBAL_PROJECT` for a global — never the surfacing
    // project, so the trail dedups fleet-wide per (entry, day).
    let stored = loaded
        .projects
        .get(&entry.id)
        .cloned()
        .unwrap_or_else(|| project.clone());
    let (already, day) = crate::memory_store::write_use_row(ledger, &stored, &entry.id)?;
    let mut entry_json = json!({"id": entry.id, "key": entry.key});
    if let Some(state) = state {
        entry_json["state"] = json!(state.as_str());
    }
    let out = json!({
        "outcome": "used",
        "already": already,
        "day": day,
        "project": stored,
        "entry": entry_json,
    });
    Ok(with_unreadable(out, loaded.unreadable))
}

pub fn switch(
    root: &Path,
    on: bool,
    note: Option<String>,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    switch_scoped(root, on, note, harness, Scope::default())
}

pub fn switch_scoped(
    root: &Path,
    on: bool,
    note: Option<String>,
    harness: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    switch_inner(root, &Ledger::open()?, on, note, harness, scope)
}

pub fn switch_with(
    root: &Path,
    ledger: &Ledger,
    on: bool,
    note: Option<String>,
) -> Result<Value, LedgerError> {
    switch_with_scope(root, ledger, on, note, Scope::default())
}

pub fn switch_with_scope(
    root: &Path,
    ledger: &Ledger,
    on: bool,
    note: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    switch_inner(root, ledger, on, note, None, scope)
}

fn switch_inner(
    root: &Path,
    ledger: &Ledger,
    on: bool,
    note: Option<String>,
    harness: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    check_note(note.as_deref())?;
    let project = resolve_scope(root, &scope)?;
    let loaded = load(ledger, &project)?;
    if loaded.view.enabled == on {
        let mut out = json!({"outcome": "unchanged", "enabled": on});
        if note.is_some() {
            out["note_recorded"] = json!(false);
            out["message"] = json!(
                "the switch already stood there; nothing was written, so --note was not recorded"
            );
        }
        return Ok(with_unreadable(out, loaded.unreadable));
    }
    let kind = if on { Kind::On } else { Kind::Off };
    let at = stamp(loaded.now, &loaded.events, None);
    let mut event = new_event(kind, None, at, harness);
    event.note = note;
    write_event(ledger, &project, &event)?;
    let mut events = loaded.events.clone();
    events.push(event.clone());
    let view = fold(&loaded.data, events, loaded.unreadable);
    let out = json!({
        "outcome": if on { "lifecycle_on" } else { "lifecycle_off" },
        "enabled": view.enabled,
        "event": serde_json::to_value(&event).unwrap_or(Value::Null),
    });
    Ok(with_unreadable(out, loaded.unreadable))
}

/// What an `archive` command names an entry by: the 8-character prefix when the id is
/// lowercase hex and no other ledger id starts with it, else the shortest prefix (8 or more) that
/// is unique, else the full id (a non-hex, imported id is only accepted whole).
pub(crate) fn id_ref(data: &MemoryLedger, id: &str) -> String {
    let hex = id
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if hex {
        for n in 8..id.len() {
            let prefix = &id[..n];
            if !data
                .entries
                .iter()
                .any(|e| e.id != id && e.id.starts_with(prefix))
            {
                return prefix.to_string();
            }
        }
    }
    id.to_string()
}

/// `--lean` for the lifecycle verbs, one line, no empty field: a verb prints
/// `<outcome> <entry id> <state>`; `lifecycle` prints `lifecycle_on` / `lifecycle_off`, or
/// `unchanged on|off` when the switch already stood there. When the read could not use some
/// lifecycle rows, ` lifecycle_unreadable=<n>` is appended (the JSON's hint is not repeated:
/// `cort memory recall --all` finds anything hidden).
pub fn render_lean(verb: &str, payload: &Value) -> String {
    let outcome = lean_field(payload["outcome"].as_str().unwrap_or(""));
    let mut line = if verb == "lifecycle" {
        if payload["outcome"] == "unchanged" {
            let state = if payload["enabled"] == true {
                "on"
            } else {
                "off"
            };
            format!("{outcome} {state}")
        } else {
            outcome
        }
    } else if verb == "use" {
        // 2c §2.3's lean shape: `used <id>` (no state — the trail, not a lifecycle decision).
        let entry = &payload["entry"];
        format!(
            "{outcome} {}",
            lean_field(entry["id"].as_str().unwrap_or(""))
        )
    } else {
        let entry = &payload["entry"];
        format!(
            "{outcome} {} {}",
            lean_field(entry["id"].as_str().unwrap_or("")),
            lean_field(entry["state"].as_str().unwrap_or(""))
        )
    };
    if let Some(n) = payload["lifecycle_unreadable"].as_u64().filter(|n| *n > 0) {
        line.push_str(&format!(" lifecycle_unreadable={n}"));
    }
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every kind's id keeps the framing `kind \0 entry \0 machine \0 recorded_at`, so no
    /// already-written event id is reinterpreted.
    #[test]
    fn event_ids_keep_1a_framing() {
        let at = 1_700_000_000_000_000_000i128;
        let machine = crate::usage::machine_id();
        for (kind, name, entry) in [
            (Kind::On, "on", ""),
            (Kind::Off, "off", ""),
            (Kind::Promote, "promote", "entry1"),
            (Kind::Archive, "archive", "entry1"),
            (Kind::Drop, "drop", "entry1"),
            (Kind::Restore, "restore", "entry1"),
            (Kind::Wrong, "wrong", "entry1"),
        ] {
            let event = new_event(
                kind,
                if entry.is_empty() { None } else { Some(entry) },
                at,
                None,
            );
            let old = crate::memory::hash(format!("{name}\0{entry}\0{machine}\0{at}").as_bytes());
            assert_eq!(event.id, old[..16].to_string(), "{name}");
        }
    }
}
