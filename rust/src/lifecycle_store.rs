//! Write verbs of the memory lifecycle (issue #11, phase 1a; wrong-marking and `--project`
//! binding from phase 2c t1; the cited `use` verb from phase 2c t2): `promote`, `archive`,
//! `drop`, `restore`, `mark-wrong`, `use` and the per-project switch.
//! Each reads the ledger and the lifecycle rows in one pipeline, folds them
//! at the current time, checks the transition, and writes one event under the bound project id
//! (the caller's by default, a stored id verbatim under `--project`, the global namespace under
//! `--scope global`) with the ledger's checked-write rule (insert by id, read the id back when
//! the response is lost). Every refusal starts with its code word and names the next step;
//! nothing is written on any of them.

use crate::memory::{active_entries, MemoryEntry, MemoryLedger};
use crate::memory_lifecycle::{
    allowed, fold, kind_name, stamp, Kind, LifecycleEvent, LifecycleView, State,
};
use crate::memory_store::{
    execute_provisioned, outcome_unknown, project, resolve_one, Ledger, LedgerError,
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
    Promote,
    Archive,
    Drop,
    Restore,
    Wrong,
}

impl Verb {
    fn kind(self) -> Kind {
        match self {
            Self::Promote => Kind::Promote,
            Self::Archive => Kind::Archive,
            Self::Drop => Kind::Drop,
            Self::Restore => Kind::Restore,
            Self::Wrong => Kind::Wrong,
        }
    }

    fn outcome(self) -> &'static str {
        match self {
            Self::Promote => "promoted",
            Self::Archive => "archived",
            Self::Drop => "dropped",
            Self::Restore => "restored",
            Self::Wrong => "marked_wrong",
        }
    }

    /// `archive`/`drop` release a user-mentioning entry only with evidence; `mark-wrong`
    /// demands evidence for every entry, on its own arm in `act_inner`.
    fn releases(self) -> bool {
        matches!(self, Self::Archive | Self::Drop)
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
    let view = fold(&data, rows.events.clone(), rows.unreadable, now, None);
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

fn off_error(global: bool) -> LedgerError {
    // #20 §5.1: a tier verb bound to the global namespace names the `--scope global` switch
    // command — the bare form would switch the caller's project, not the namespace it bound.
    let message = if global {
        "the global namespace's lifecycle is not switched on; nothing was written; run `cort memory lifecycle on --scope global` first"
    } else {
        "this project's lifecycle is not switched on; nothing was written; run `cort memory lifecycle on` first"
    };
    refuse("memory_lifecycle_off", message, json!({}))
}

fn new_event(
    kind: Kind,
    entry: Option<&str>,
    recorded_at: i128,
    harness: Option<String>,
) -> LifecycleEvent {
    let machine = crate::usage::machine_id();
    let digest = crate::memory::hash(
        format!(
            "{}\0{}\0{machine}\0{recorded_at}",
            kind_name(kind),
            entry.unwrap_or("")
        )
        .as_bytes(),
    );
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

/// Insert one event by id. A lost response is settled by reading the id back: found means it
/// landed, absent means it did not, and an unreadable answer is `OutcomeUnknown` with the id.
fn write_event(ledger: &Ledger, project: &str, event: &LifecycleEvent) -> Result<(), LedgerError> {
    let body = serde_json::to_string(event).map_err(|e| LedgerError::Message(e.to_string()))?;
    let args = vec![
        Cell::Text(project.into()),
        Cell::Text(event.id.clone()),
        Cell::Text(body),
    ];
    match execute_provisioned(ledger.db(), INSERT, args) {
        Ok(result) if result.affected_row_count == 1 => Ok(()),
        Ok(result) if result.affected_row_count == 0 => Err(refuse(
            "memory_event_exists",
            format!(
                "lifecycle event {} already exists; nothing was written",
                event.id
            ),
            json!({"id": event.id}),
        )),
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
    let view = fold(&loaded.data, events, loaded.unreadable, loaded.now, None);
    let mut out = json!({"id": entry.id, "key": entry.key});
    if let Some(s) = view.entries.get(&entry.id) {
        out["state"] = json!(s.state.as_str());
        if let Some(due) = s.due_at_ns {
            out["due_at"] = json!(due.to_string());
            out["due_at_utc"] = json!(crate::memory_tiers::utc_iso(due));
        }
    }
    out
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

/// Follow `supersedes`/`resolves` from `id` to the entry that is active now (a -> b -> c names c).
fn active_successor(data: &MemoryLedger, id: &str) -> Option<String> {
    let active = active_entries(data);
    let mut current = id.to_string();
    // A chain cannot be longer than the ledger; the bound only stops a malformed cycle.
    for _ in 0..=data.entries.len() {
        let next = data.entries.iter().find(|e| {
            e.supersedes.as_deref() == Some(current.as_str()) || e.resolves.contains(&current)
        })?;
        if active.iter().any(|e| e.id == next.id) {
            return Some(next.id.clone());
        }
        current = next.id.clone();
    }
    None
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
            "--superseded-by and --quote belong to archive, drop and mark-wrong",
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
    if !already_wrong && !allowed(state).contains(&kind) {
        let verbs: Vec<&str> = allowed(state).iter().map(|k| kind_name(*k)).collect();
        return Err(refuse(
            "memory_lifecycle_not_allowed",
            format!(
                "{} cannot {} from state={}; allowed: {}",
                entry.id,
                kind_name(kind),
                state.as_str(),
                verbs.join(", ")
            ),
            json!({"id": entry.id, "state": state.as_str(), "allowed": verbs}),
        ));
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
    let view = fold(&loaded.data, events, loaded.unreadable, loaded.now, None);
    let out = json!({
        "outcome": if on { "lifecycle_on" } else { "lifecycle_off" },
        "enabled": view.enabled,
        "epoch": view.epoch_ns.map(|e| e.to_string()),
        "epoch_utc": view.epoch_ns.map(crate::memory_tiers::utc_iso),
        "event": serde_json::to_value(&event).unwrap_or(Value::Null),
    });
    Ok(with_unreadable(out, loaded.unreadable))
}

const STATES: [State; 7] = [
    State::ShortTerm,
    State::ShortTermExpired,
    State::LongTerm,
    State::ForgettingCandidate,
    State::Archived,
    State::Dropped,
    State::Wrong,
];

pub fn review(root: &Path, all: bool) -> Result<Value, LedgerError> {
    review_scoped(root, all, ReviewScope::Caller)
}

pub fn review_scoped(root: &Path, all: bool, scope: ReviewScope) -> Result<Value, LedgerError> {
    review_with_scope(root, &Ledger::open()?, all, now_ns()?, scope)
}

/// Which namespaces `cort memory review` lists (#20 §5.3/§6.3, t5): the caller's component
/// merged with the global namespace's enabled dues (`Caller`, the default), or the global
/// namespace alone (`Global`, the `--scope global` filter). Whole-system enumeration over
/// every project is 2c t4's (§6.3's adoption pointer), not this ticket's: no `DISTINCT`
/// namespace scan happens here, and when 2c t4 lands it generalises the merge below.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReviewScope {
    #[default]
    Caller,
    Global,
}

/// One namespace's review, before any merge: the shape today's caller-scoped `review_with`
/// computed for the caller's project, parameterised by the namespace it read. `due` items
/// carry their numeric `due_at` beside the JSON so two namespaces merge in the one due order
/// without re-parsing the rendered timestamps.
struct NamespaceReview {
    enabled: bool,
    epoch_ns: Option<i128>,
    counts: serde_json::Map<String, Value>,
    due: Vec<(i128, Value)>,
    hidden: Vec<Value>,
    superseded: Vec<Value>,
    orphans: Vec<Value>,
    unreadable: usize,
    entries: usize,
    what_if: bool,
}

#[allow(clippy::too_many_arguments)]
fn review_namespace(
    ledger: &Ledger,
    project_id: &str,
    all: bool,
    now_ns: i128,
    what_if_if_disabled: bool,
    global: bool,
) -> Result<NamespaceReview, LedgerError> {
    let (data, rows) = ledger.read_with_lifecycle(project_id)?;
    let unreadable = rows.unreadable;
    let mut view = fold(&data, rows.events.clone(), unreadable, now_ns, None);
    let enabled = view.enabled;
    let what_if = !enabled && what_if_if_disabled;
    if what_if {
        view = fold(&data, rows.events, unreadable, now_ns, Some(now_ns));
    }
    let entries = active_entries(&data);
    let mut counts = serde_json::Map::new();
    for state in STATES {
        let n = entries
            .iter()
            .filter(|e| view.entries.get(&e.id).is_some_and(|s| s.state == state))
            .count();
        counts.insert(state.as_str().to_string(), json!(n));
    }
    let recorded_utc = |entry: &MemoryEntry| {
        crate::memory_tiers::parse_recorded_ns(&entry.recorded_at).map(crate::memory_tiers::utc_iso)
    };
    let label_global = |item: &mut Value, entry: &MemoryEntry| {
        if global {
            item["scope"] = json!("global");
            if let Some(origin) = &entry.origin_project {
                item["origin_project"] = json!(origin);
            }
        }
    };
    let mut due_raw: Vec<(i128, &MemoryEntry, State)> = entries
        .iter()
        .filter_map(|e| {
            let s = view.entries.get(&e.id)?;
            s.state
                .is_due()
                .then(|| (s.due_at_ns.unwrap_or(i128::MAX), *e, s.state))
        })
        .collect();
    due_raw.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));
    let due: Vec<(i128, Value)> = due_raw
        .iter()
        .map(|(due_at, entry, state)| {
            let mut item = json!({
                "id": entry.id,
                "key": entry.key,
                "claim": entry.claim,
                "state": state.as_str(),
                "mentions_user": mentions_user(&entry.key, &entry.claim),
                "id_ref": id_ref(&data, &entry.id),
                "commands": if enabled {
                    commands(&id_ref(&data, &entry.id), entry, *state, global)
                } else {
                    Vec::new()
                },
            });
            label_global(&mut item, entry);
            if let Some(at) = recorded_utc(entry) {
                item["recorded_at_utc"] = json!(at);
            }
            if *due_at != i128::MAX {
                item["due_at_utc"] = json!(crate::memory_tiers::utc_iso(*due_at));
            }
            (*due_at, item)
        })
        .collect();
    let (mut hidden, mut superseded, mut orphans) = (Vec::new(), Vec::new(), Vec::new());
    if all {
        let mut hidden_entries: Vec<&MemoryEntry> = entries
            .iter()
            .copied()
            .filter(|e| view.entries.get(&e.id).is_some_and(|s| s.state.is_hidden()))
            .collect();
        hidden_entries.sort_by(|a, b| a.id.cmp(&b.id));
        hidden = hidden_entries
            .iter()
            .filter_map(|entry| {
                let s = view.entries.get(&entry.id)?;
                let mut item = json!({"id": entry.id, "id_ref": id_ref(&data, &entry.id), "key": entry.key, "state": s.state.as_str()});
                label_global(&mut item, entry);
                if let Some(at) = recorded_utc(entry) {
                    item["recorded_at_utc"] = json!(at);
                }
                if let Some(last) = last_applied_release(s.state, &s.history) {
                    for (field, value) in [
                        ("quote", &last.quote),
                        ("superseded_by", &last.superseded_by),
                        ("note", &last.note),
                    ] {
                        if let Some(v) = value {
                            item[field] = json!(v);
                        }
                    }
                }
                Some(item)
            })
            .collect::<Vec<_>>();
        superseded = view
            .superseded
            .iter()
            .map(|(id, events)| {
                let mut item = json!({"id": id, "events": events.len()});
                if global {
                    item["scope"] = json!("global");
                }
                item
            })
            .collect::<Vec<_>>();
        orphans = view
            .orphans
            .iter()
            .map(|e| {
                let mut orphan = json!({"id": e.id, "kind": kind_name(e.kind)});
                if global {
                    orphan["scope"] = json!("global");
                }
                if let Some(entry) = &e.entry {
                    orphan["entry"] = json!(entry);
                }
                orphan
            })
            .collect::<Vec<_>>();
    }
    Ok(NamespaceReview {
        enabled,
        epoch_ns: view.epoch_ns,
        counts,
        due,
        hidden,
        superseded,
        orphans,
        unreadable,
        entries: data.entries.len(),
        what_if,
    })
}

/// What is due for review, and how to settle each item. Read-only. A project whose lifecycle is
/// off answers `lifecycle: "off"` with a what-if: the fold with the epoch set to `now_ns` and
/// every existing event applied, which is what `cort memory lifecycle on` would place today.
///
/// `ReviewScope::Caller` (the default) adds the global namespace's *enabled* dues to the
/// caller's queue (#20 §6.3 steps 4–5, the review twin of t4's weekend line): each global
/// item labelled `scope: "global"` with its `origin_project` and `--scope global` settling
/// commands, merged in the one `(due_at, id)` order. A disabled global namespace contributes
/// nothing — no what-if dues from beside the caller; the caller's own what-if survives as
/// today. With no global entries the answer is byte-identical to the caller-only review.
/// `ReviewScope::Global` lists the global namespace alone, its off state keeping the
/// caller's what-if posture for the named namespace. Enumeration of every other project is
/// 2c t4's, adopted by reference (§6.3); this function reads exactly two namespaces.
pub fn review_with(
    root: &Path,
    ledger: &Ledger,
    all: bool,
    now_ns: i128,
) -> Result<Value, LedgerError> {
    review_with_scope(root, ledger, all, now_ns, ReviewScope::Caller)
}

pub fn review_with_scope(
    root: &Path,
    ledger: &Ledger,
    all: bool,
    now_ns: i128,
    scope: ReviewScope,
) -> Result<Value, LedgerError> {
    let global_id = crate::memory_store::global_project();
    let (base, globals_due, scoped_global) = match scope {
        ReviewScope::Global => {
            let ns = review_namespace(ledger, global_id, all, now_ns, true, true)?;
            let due = ns.due.len();
            (ns, Some(due), true)
        }
        ReviewScope::Caller => {
            let caller = review_namespace(ledger, &project(root)?, all, now_ns, true, false)?;
            let global = review_namespace(ledger, global_id, all, now_ns, false, true)?;
            let due = global.due.len();
            let globals_due = (global.entries > 0).then_some(due);
            let mut merged = caller;
            for (state, n) in &global.counts {
                let current = merged.counts[state.as_str()].as_u64().unwrap_or(0);
                merged.counts[state.as_str()] = json!(current + n.as_u64().unwrap_or(0));
            }
            merged.due.extend(global.due);
            merged.due.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1["id"].as_str().cmp(&b.1["id"].as_str()))
            });
            merged.hidden.extend(global.hidden);
            merged
                .hidden
                .sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
            merged.superseded.extend(global.superseded);
            merged.orphans.extend(global.orphans);
            merged.unreadable += global.unreadable;
            (merged, globals_due, false)
        }
    };
    let items: Vec<Value> = base.due.into_iter().map(|(_, item)| item).collect();
    let mut out = json!({
        "lifecycle": if base.enabled { "on" } else { "off" },
        "epoch_utc": base.epoch_ns.map(crate::memory_tiers::utc_iso),
        "counts": base.counts,
        "items": items,
    });
    if scoped_global {
        out["scope"] = json!("global");
    }
    if let Some(due) = globals_due {
        out["globals_due"] = json!(due);
    }
    if base.what_if {
        out["what_if"] = json!(
            "epoch = now: what `cort memory lifecycle on` would place today; nothing is switched on or written"
        );
    }
    if all {
        out["hidden"] = json!(base.hidden);
        out["superseded"] = json!(base.superseded);
        out["orphans"] = json!(base.orphans);
    }
    Ok(with_unreadable(out, base.unreadable))
}

/// What an `archive`/`drop` command names an entry by: the 8-character prefix when the id is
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

/// The `archive`/`drop` event that put the entry in its hidden state: replay the history, taking
/// only events of the kind the final state names, skipping those that arrive while hidden and
/// letting a `restore` of a hidden entry reopen it. Inert and unknown events never qualify.
fn last_applied_release(state: State, history: &[LifecycleEvent]) -> Option<&LifecycleEvent> {
    let kind = match state {
        State::Archived => Kind::Archive,
        State::Dropped => Kind::Drop,
        State::Wrong => Kind::Wrong,
        _ => return None,
    };
    let mut hidden = false;
    let mut applied = None;
    for event in history {
        if event.kind == kind && !hidden {
            hidden = true;
            applied = Some(event);
        } else if event.kind == Kind::Restore && hidden {
            hidden = false;
        }
    }
    applied
}

/// The commands that settle an item, complete and runnable apart from the two placeholders
/// (`<id>`, `<the user's words>`) an entry that mentions the user needs filled in. A global
/// item's commands carry `--scope global` (#20 §5.3: once the sugar exists it is what
/// `commands()` prints — the same binding as `--project <GLOBAL_PROJECT>` by the resolution
/// order, runnable as printed from any project).
fn commands(id8: &str, entry: &MemoryEntry, state: State, global: bool) -> Vec<String> {
    let suffix = if global { " --scope global" } else { "" };
    let release = |verb: &str| {
        if mentions_user(&entry.key, &entry.claim) {
            vec![
                format!("cort memory {verb} {id8} --superseded-by <id>{suffix}"),
                format!("cort memory {verb} {id8} --quote '<the user's words>'{suffix}"),
            ]
        } else {
            vec![format!("cort memory {verb} {id8}{suffix}")]
        }
    };
    match state {
        State::ShortTermExpired => {
            let mut out = vec![format!("cort memory promote {id8}{suffix}")];
            out.extend(release("drop"));
            out
        }
        State::ForgettingCandidate => release("archive"),
        _ => Vec::new(),
    }
}

/// `--lean` for `review`: a header `review lifecycle=<on|off> epoch_utc=<..> due=<n>` plus a
/// count per state, then one TSV line per item
/// `<id ref>\t<state>\t<due_at_utc>\t<mentions_user y|n>\t<key>` (the id as the commands name it);
/// with `--all`, one line each for `hidden`, `superseded` and `orphan` entries. No field is ever
/// empty (`-`).
pub fn render_review_lean(report: &Value) -> String {
    let mut out = format!(
        "review lifecycle={} epoch_utc={} due={}",
        lean_field(report["lifecycle"].as_str().unwrap_or("")),
        lean_field(report["epoch_utc"].as_str().unwrap_or("")),
        report["items"].as_array().map_or(0, Vec::len)
    );
    for state in STATES {
        let n = report["counts"][state.as_str()].as_u64().unwrap_or(0);
        out.push_str(&format!(" {}={n}", state.as_str()));
    }
    if let Some(n) = report["lifecycle_unreadable"].as_u64().filter(|n| *n > 0) {
        out.push_str(&format!(" lifecycle_unreadable={n}"));
    }
    if report["scope"] == "global" {
        out.push_str(" scope=global");
    }
    if let Some(n) = report["globals_due"].as_u64() {
        out.push_str(&format!(" globals_due={n}"));
    }
    out.push('\n');
    for item in report["items"].as_array().into_iter().flatten() {
        let fields = [
            lean_field(item["id_ref"].as_str().unwrap_or("")),
            lean_field(item["state"].as_str().unwrap_or("")),
            lean_field(item["due_at_utc"].as_str().unwrap_or("")),
            if item["mentions_user"] == true {
                "y"
            } else {
                "n"
            }
            .to_string(),
            lean_field(item["key"].as_str().unwrap_or("")),
        ];
        out.push_str(&fields.join("\t"));
        out.push('\n');
    }
    // `--all` sections: one line each, led by the section name.
    let text = |v: &Value, k: &str| lean_field(v[k].as_str().unwrap_or(""));
    for h in report["hidden"].as_array().into_iter().flatten() {
        let fields = [
            "hidden".to_string(),
            text(h, "id_ref"),
            text(h, "state"),
            text(h, "key"),
        ];
        out.push_str(&fields.join("\t"));
        out.push('\n');
    }
    for s in report["superseded"].as_array().into_iter().flatten() {
        let fields = [
            "superseded".to_string(),
            text(s, "id"),
            s["events"].as_u64().unwrap_or(0).to_string(),
        ];
        out.push_str(&fields.join("\t"));
        out.push('\n');
    }
    for o in report["orphans"].as_array().into_iter().flatten() {
        let fields = [
            "orphan".to_string(),
            text(o, "id"),
            text(o, "kind"),
            text(o, "entry"),
        ];
        out.push_str(&fields.join("\t"));
        out.push('\n');
    }
    out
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
