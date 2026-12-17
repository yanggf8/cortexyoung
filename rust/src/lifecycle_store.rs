//! Write verbs of the memory lifecycle (issue #11, phase 1a; wrong-marking and `--project`
//! binding from phase 2c t1; the cited `use` verb from phase 2c t2; `parent`/`tag` and
//! `promote --parent` from phase 2b t2): `promote`, `archive`, `drop`, `restore`,
//! `mark-wrong`, `use`, `parent`, `tag` and the per-project switch.
//! Each reads the ledger and the lifecycle rows in one pipeline, folds them
//! at the current time, checks the transition, and writes one event under the bound project id
//! (the caller's by default, a stored id verbatim under `--project`, the global namespace under
//! `--scope global`) with the ledger's checked-write rule (insert by id, read the id back when
//! the response is lost). Every refusal starts with its code word and names the next step;
//! nothing is written on any of them.

use crate::memory::{active_entries, MemoryEntry, MemoryLedger};
use crate::memory_lifecycle::{
    active_successor, allowed, fold, kind_name, parent_link_refusal, stamp, Kind, LifecycleEvent,
    LifecycleView, ParentRefusal, State, MAX_ANCESTORS,
};
use crate::memory_store::{
    execute_provisioned, outcome_unknown, project, resolve_one, Ledger, LedgerError, COMPONENT,
};
use crate::memory_strength::{
    decode_use_rows, is_forgetting_candidate, last_activity, strength, DecodedUse, UseRow,
    SCORE_BASIS_UNMEASURED,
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

/// 2b §3.2's tag bounds — ratified under spec §10/D6 by t5's measurement (2026-12-14,
/// i51149R3050, read-only against the shared TursoDB): this component held zero `tag`
/// events then (longest stored name/value: 0/0 bytes), so no observed tag comes near either
/// cap and nothing in the tree statement's cost turns on them. Ratified as a stated guess
/// in the `--note` (300) / `--quote` (600) family, with this revisit trigger: the first
/// stored tag past half a cap, or any `memory_tag_invalid` cap refusal in practice. One
/// place each: the `tag` verb validates here and `record --tag` (t3) reuses the constants.
pub(crate) const MAX_TAG_NAME_BYTES: usize = 32;
pub(crate) const MAX_TAG_VALUE_BYTES: usize = 64;
/// 2b §3.2: derived-tag names (§4.2's `machine`/`source`, plus `harness` reserved against
/// a future harness stamp) are refused for user tags.
const RESERVED_TAG_NAMES: [&str; 3] = ["machine", "source", "harness"];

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

/// 2b §1: `pub(crate)` so `record --tag` (t3) mints ids identically to the lifecycle verbs.
pub(crate) fn new_event(
    kind: Kind,
    entry: Option<&str>,
    recorded_at: i128,
    harness: Option<String>,
) -> LifecycleEvent {
    new_event_with(kind, entry, recorded_at, harness, None, None, None)
}

/// `new_event` with the 2b payload fields. The digest input is the 1a framing
/// (`kind \0 entry \0 machine \0 recorded_at`) byte for byte for every 1a kind, so no
/// already-written event id is reinterpreted; the `parent`/`tag` kinds append `\0`-joined
/// payload segments after it, framed so absence cannot alias a present value: `parent=<id>`
/// or `parent=` + `\x01`, and for a tag `tag=<name>` then `value=<value>` or `value=` +
/// `\x01`. A stored value can never contain `\x01` — control characters are refused at
/// write (§3.2) — so set-vs-remove and same-nanosecond multi-tag events mint distinct ids.
pub(crate) fn new_event_with(
    kind: Kind,
    entry: Option<&str>,
    recorded_at: i128,
    harness: Option<String>,
    parent: Option<&str>,
    tag: Option<&str>,
    value: Option<&str>,
) -> LifecycleEvent {
    let machine = crate::usage::machine_id();
    let mut input = format!(
        "{}\0{}\0{machine}\0{recorded_at}",
        kind_name(kind),
        entry.unwrap_or("")
    );
    match kind {
        Kind::Parent => {
            input.push_str(&format!(
                "\0parent={}",
                parent.map_or_else(|| "\x01".to_string(), str::to_string)
            ));
        }
        Kind::Tag => {
            input.push_str(&format!(
                "\0tag={}",
                tag.map_or_else(|| "\x01".to_string(), str::to_string)
            ));
            input.push_str(&format!(
                "\0value={}",
                value.map_or_else(|| "\x01".to_string(), str::to_string)
            ));
        }
        _ => {}
    }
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
        parent: if kind == Kind::Parent {
            parent.map(str::to_string)
        } else {
            None
        },
        tag: if kind == Kind::Tag {
            tag.map(str::to_string)
        } else {
            None
        },
        value: if kind == Kind::Tag {
            value.map(str::to_string)
        } else {
            None
        },
    }
}

/// Every ledger entry the event names: the entry it acts on (`entry`), the entry covering a
/// release (`superseded_by`) and the declared parent (`parent`), deduplicated in declaration
/// order. An event naming nothing (the enable switch) inserts unguarded.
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
    push(&mut named, event.parent.as_deref());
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
    entry_snapshot(loaded, entry, std::slice::from_ref(written))
}

/// The entry as the fold leaves it with `written` applied on top of the loaded events
/// (empty for an `unchanged` answer). From 2b (§3.3) the object also carries the declared
/// `parent` id and the user `tags` when set; a pre-2b entry has neither, so every 1a
/// answer over a pre-2b ledger is byte-identical to before.
fn entry_snapshot(loaded: &Loaded, entry: &MemoryEntry, written: &[LifecycleEvent]) -> Value {
    let mut events = loaded.events.clone();
    events.extend(written.iter().cloned());
    let view = fold(&loaded.data, events, loaded.unreadable, loaded.now, None);
    let mut out = json!({"id": entry.id, "key": entry.key});
    if let Some(s) = view.entries.get(&entry.id) {
        out["state"] = json!(s.state.as_str());
        if let Some(due) = s.due_at_ns {
            out["due_at"] = json!(due.to_string());
            out["due_at_utc"] = json!(crate::memory_tiers::utc_iso(due));
        }
        if let Some(parent) = &s.parent {
            out["parent"] = json!(parent);
        }
        if !s.tags.is_empty() {
            out["tags"] = json!(s.tags);
        }
    }
    out
}

/// The 1a allowed-transition refusal, shared by the tier verbs and the 2b `parent`/`tag`
/// verbs (§3.2: a hidden entry takes neither, refused exactly as 1a refuses).
fn allowed_or_refuse(entry: &MemoryEntry, state: State, kind: Kind) -> Result<(), LedgerError> {
    if allowed(state).contains(&kind) {
        return Ok(());
    }
    let verbs: Vec<&str> = allowed(state).iter().map(|k| kind_name(*k)).collect();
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

// The successor walk itself is `memory_lifecycle::active_successor`'s (2b §2.3 step 1:
// one owner, called here by `find_active`).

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

/// A `parent` target check (2b §3.2), run before any write: the target resolves as 1a
/// resolves ids (unknown/ambiguous named by `resolve_one`, a superseded id refused
/// `memory_entry_superseded` naming its successor by `find_active`), is not the child
/// itself, is active and visible in a long-term base state (`long_term` or
/// `forgetting_candidate`), and the link closes no cycle and keeps the child within
/// [`MAX_ANCESTORS`] ancestors — the walk itself is `memory_lifecycle`'s
/// `parent_link_refusal`, the one owner the fold's §2.2 pass shares. Returns the target's
/// full id. Resolution is over the bound component's ledger, like every 1a successor
/// check: a target in another namespace is not named here; bind that namespace instead.
fn check_parent_target(
    loaded: &Loaded,
    entry: &MemoryEntry,
    raw: &str,
) -> Result<String, LedgerError> {
    let target = find_active(&loaded.data, raw)?.id.clone();
    if target == entry.id {
        return Err(refuse(
            "memory_parent_invalid",
            format!(
                "parent target {target} is the entry itself; an entry cannot be its own parent; nothing was written"
            ),
            json!({"id": entry.id, "parent": target}),
        ));
    }
    let state = loaded
        .view
        .state_of(&target)
        .ok_or_else(|| LedgerError::Message(format!("{target} has no lifecycle state")))?;
    if !matches!(state, State::LongTerm | State::ForgettingCandidate) {
        return Err(refuse(
            "memory_parent_invalid",
            format!(
                "{target} is {}; a parent must be long_term or forgetting_candidate; nothing was written",
                state.as_str()
            ),
            json!({"id": entry.id, "parent": target, "parent_state": state.as_str()}),
        ));
    }
    let declared: std::collections::HashMap<String, Option<String>> = loaded
        .view
        .entries
        .iter()
        .map(|(id, s)| (id.clone(), s.parent.clone()))
        .collect();
    match parent_link_refusal(&declared, &loaded.data, &entry.id, &target) {
        None => Ok(target),
        Some(ParentRefusal::Cycle(chain)) => Err(refuse(
            "memory_parent_cycle",
            format!(
                "parent {target} would close a cycle: {} reaches {}; nothing was written",
                chain.join(" > "),
                entry.id
            ),
            json!({"id": entry.id, "parent": target, "chain": chain}),
        )),
        Some(ParentRefusal::Depth(chain)) => Err(refuse(
            "memory_parent_invalid",
            format!(
                "parent {target} would give {} more than {MAX_ANCESTORS} ancestors: {}; nothing was written",
                entry.id,
                chain.join(" > ")
            ),
            json!({"id": entry.id, "parent": target, "chain": chain}),
        )),
    }
}

/// Refuse `memory_lifecycle_off` when `project`'s switch is off (2b §3.1, entry-first
/// gating for `record --tag`): the caller runs this before any write, so a switch-off
/// namespace records no entry either. `global` only words the switch command.
pub(crate) fn ensure_enabled(
    ledger: &Ledger,
    project: &str,
    global: bool,
) -> Result<(), LedgerError> {
    let loaded = load(ledger, project)?;
    if loaded.view.enabled {
        Ok(())
    } else {
        Err(off_error(global))
    }
}

/// One validated tag change (§3.1's delta per name, D1): set `name` to `value`, or remove
/// `name` when `value` is `None`. `name` is the stored form (trimmed, lowercased).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TagOp {
    pub(crate) name: String,
    pub(crate) value: Option<String>,
}

fn tag_refuse(code: &'static str, message: impl Into<String>, detail: Value) -> LedgerError {
    refuse(code, message, detail)
}

/// A tag name, whole-argument form (`--remove`, and the name half of a set): after
/// trimming, 1–[`MAX_TAG_NAME_BYTES`] bytes, no whitespace, no control characters, no
/// `=`; stored lowercased (Rust `to_lowercase`, §3.2). Caps are refusals naming the
/// bound and the limit, never truncations — `--note`'s pattern.
fn check_tag_name(raw: &str) -> Result<String, LedgerError> {
    check_tag_name_inner(raw, false)
}

/// `check_tag_name` with the reserved-name refusal lifted: a recall filter may name the
/// derived tags (`machine`/`source`/`harness`, §4.2) it matches against, so `--tag` parsing
/// shares this one validation and skips only that last check.
fn check_tag_name_inner(raw: &str, allow_reserved: bool) -> Result<String, LedgerError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(tag_refuse(
            "memory_tag_invalid",
            "tag name is empty after trimming; give a name of 1-32 bytes",
            json!({"bytes": name.len(), "field": "name"}),
        ));
    }
    if name.len() > MAX_TAG_NAME_BYTES {
        return Err(tag_refuse(
            "memory_tag_invalid",
            format!(
                "tag name is {} bytes; the limit is {MAX_TAG_NAME_BYTES}",
                name.len()
            ),
            json!({"bytes": name.len(), "limit": MAX_TAG_NAME_BYTES, "field": "name"}),
        ));
    }
    if name.contains('=') {
        return Err(tag_refuse(
            "memory_tag_invalid",
            format!("tag name {name:?} contains `=`; a name cannot contain `=`"),
            json!({"bytes": name.len(), "field": "name"}),
        ));
    }
    if name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(tag_refuse(
            "memory_tag_invalid",
            format!(
                "tag name {name:?} contains whitespace or a control character; nothing was written"
            ),
            json!({"bytes": name.len(), "field": "name"}),
        ));
    }
    let lowered = name.to_lowercase();
    if !allow_reserved && RESERVED_TAG_NAMES.contains(&lowered.as_str()) {
        return Err(tag_refuse(
            "memory_tag_reserved",
            format!(
                "tag `{lowered}` is reserved: machine, source and harness are derived tags, not user tags; nothing was written"
            ),
            json!({"tag": lowered}),
        ));
    }
    Ok(lowered)
}

/// A tag value, set form: after trimming, 1–[`MAX_TAG_VALUE_BYTES`] bytes, no control
/// characters (whitespace inside is allowed and kept); case preserved (§3.2).
fn check_tag_value(name: &str, raw: &str) -> Result<String, LedgerError> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(tag_refuse(
            "memory_tag_invalid",
            format!(
                "tag value for `{name}` is empty; a value is 1-{MAX_TAG_VALUE_BYTES} bytes (remove the tag with --remove {name} instead)"
            ),
            json!({"bytes": value.len(), "field": "value"}),
        ));
    }
    if value.len() > MAX_TAG_VALUE_BYTES {
        return Err(tag_refuse(
            "memory_tag_invalid",
            format!(
                "tag value for `{name}` is {} bytes; the limit is {MAX_TAG_VALUE_BYTES}",
                value.len()
            ),
            json!({"bytes": value.len(), "limit": MAX_TAG_VALUE_BYTES, "field": "value"}),
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(tag_refuse(
            "memory_tag_invalid",
            format!("tag value for `{name}` contains a control character; nothing was written"),
            json!({"bytes": value.len(), "field": "value"}),
        ));
    }
    Ok(value.to_string())
}

/// One `<name>=<value>` set argument, split at the first `=`.
pub(crate) fn parse_tag_set(raw: &str) -> Result<TagOp, LedgerError> {
    match raw.split_once('=') {
        Some((name, value)) => {
            let name = check_tag_name(name)?;
            let value = check_tag_value(&name, value)?;
            Ok(TagOp {
                name,
                value: Some(value),
            })
        }
        None => Err(tag_refuse(
            "memory_tag_invalid",
            format!("tag {raw:?} is not <name>=<value>; nothing was written"),
            json!({"bytes": raw.trim().len(), "field": "name"}),
        )),
    }
}

/// One `--remove <name>` argument, validated whole as a name.
pub(crate) fn parse_tag_remove(raw: &str) -> Result<TagOp, LedgerError> {
    Ok(TagOp {
        name: check_tag_name(raw)?,
        value: None,
    })
}

/// One `--tag` recall filter (§4.2): `name` (any value) or `name=value` (exact value),
/// refused before any read on an empty name, an empty value after `=`, or a name with
/// whitespace (`memory_tag_invalid`, §3.2's detail shape). The name goes through the write
/// side's one validation (`check_tag_name_inner`) with the reserved refusal lifted — the
/// derived names are exactly what a filter may match (`harness` matches nothing, §10.1).
/// The value shares `check_tag_value`'s trim/empty/control rules but not its 64-byte write
/// cap: a `source=` filter names a path, which no stored tag value bounds. Duplicate names
/// across flags are not refused (that rule is §3.2's write-call rule): AND semantics make
/// `a=1 --tag a=2` simply match nothing, and `a=1 --tag a=1` the same as one flag.
pub(crate) fn parse_tag_filter(
    raw: &str,
) -> Result<crate::memory_lifecycle::TagFilter, LedgerError> {
    match raw.split_once('=') {
        Some((name, value)) => {
            let name = check_tag_name_inner(name, true)?;
            let value = value.trim();
            if value.is_empty() {
                return Err(tag_refuse(
                    "memory_tag_invalid",
                    format!(
                        "tag filter {raw:?} has an empty value for `{name}`; give <name>=<value> or just <name>"
                    ),
                    json!({"bytes": value.len(), "field": "value"}),
                ));
            }
            if value.chars().any(char::is_control) {
                return Err(tag_refuse(
                    "memory_tag_invalid",
                    format!(
                        "tag value for `{name}` contains a control character; nothing was read"
                    ),
                    json!({"bytes": value.len(), "field": "value"}),
                ));
            }
            Ok(crate::memory_lifecycle::TagFilter {
                name,
                value: Some(value.to_string()),
            })
        }
        None => Ok(crate::memory_lifecycle::TagFilter {
            name: check_tag_name_inner(raw, true)?,
            value: None,
        }),
    }
}

/// Every `--tag` flag of one recall, parsed from the arguments alone (`parse_tag_filter`
/// each), so a refused filter is refused before any read.
pub(crate) fn parse_tag_filters(
    raws: &[String],
) -> Result<Vec<crate::memory_lifecycle::TagFilter>, LedgerError> {
    raws.iter().map(|raw| parse_tag_filter(raw)).collect()
}

/// The binding suffix a completing command must carry so it re-binds the namespace the
/// partial commit landed in (§6.5): `--scope global` for the global namespace, the stored
/// id verbatim under an explicit `--project` (never re-digested), and bare for the
/// caller's own project — a bare command there is today's byte-identical form. One
/// suffix for every partial-commit site (`record --tag`, the `tag` verb, and
/// `promote --parent`), so the binding cannot exist at one site and be forgotten at
/// another (the parent site was missed in 2b t4 and is fixed beside this builder).
fn binding_suffix(project: &str, scope: &Scope) -> String {
    if scope.global || project == crate::memory_store::global_project() {
        " --scope global".to_string()
    } else if let Some(p) = &scope.project {
        // `resolve_scope` has already refused a malformed digest before any write, so a
        // partial commit only ever sees a stored id here; anything else stays bare
        // rather than printing a `--project` the CLI would refuse.
        if is_stored_project(p) {
            format!(" --project {p}")
        } else {
            String::new()
        }
    } else {
        String::new()
    }
}

/// The idempotent completing command a partial commit names (§3.1): `before_suffix`,
/// then the same-`Scope` binding suffix, then `after_suffix` when the verb carries
/// trailing arguments (the `tag` verb's sets/removals; `promote --parent`'s completing
/// `parent` verb puts the suffix last, after its two positional ids, as `review`'s
/// settling commands do). One builder for all partial-commit sites.
fn completion_command(
    before_suffix: &str,
    after_suffix: &str,
    project: &str,
    scope: &Scope,
) -> String {
    let suffix = binding_suffix(project, scope);
    if after_suffix.is_empty() {
        format!("{before_suffix}{suffix}")
    } else {
        format!("{before_suffix}{suffix} {after_suffix}")
    }
}

/// One name per call (§3.2, rev2 S8): the same (lowercased) name twice — two sets, or a
/// set and a `--remove` together — is refused before any write, so no fold-order coin
/// flip and no event-id tie is left for the digest framing to break.
pub(crate) fn validate_tag_ops(ops: &[TagOp]) -> Result<(), LedgerError> {
    let mut seen: Vec<&str> = Vec::new();
    for op in ops {
        if seen.contains(&op.name.as_str()) {
            return Err(tag_refuse(
                "memory_tag_invalid",
                format!(
                    "tag `{}` named twice in one call; pass each name once, as a set or a --remove, not both; nothing was written",
                    op.name
                ),
                json!({"tag": op.name}),
            ));
        }
        seen.push(op.name.as_str());
    }
    Ok(())
}

/// Write `record --tag`'s tag events for an entry that has just landed (2b §3.1 step 3):
/// one checked `tag` event per pair, in flag order, under `project` (the namespace the
/// entry was written to, `GLOBAL_PROJECT` included). Any failure here is a named partial
/// commit — the entry already stands, so even a first-tag failure must name what landed
/// (possibly nothing) and the idempotent completing command, because re-running `record`
/// would meet the key taken, not write the missing tags. The detail shape is the `tag`
/// verb's partial commit (§3.1): `{"id", "tags_written", "tags_missing"}`.
pub(crate) fn write_record_tags(
    ledger: &Ledger,
    project: &str,
    scope: &Scope,
    entry_id: &str,
    ops: &[TagOp],
) -> Result<Vec<LifecycleEvent>, LedgerError> {
    let mut written: Vec<LifecycleEvent> = Vec::new();
    for op in ops {
        let at = stamp(now_ns()?, &written, Some(entry_id));
        let event = new_event_with(
            Kind::Tag,
            Some(entry_id),
            at,
            None,
            None,
            Some(&op.name),
            op.value.as_deref(),
        );
        if write_event(ledger, project, &event).is_err() {
            let missing: Vec<&TagOp> = ops[written.len()..].iter().collect();
            let completion = missing
                .iter()
                .map(|op| match &op.value {
                    Some(value) => format!("{}={value}", op.name),
                    None => format!("--remove {}", op.name),
                })
                .collect::<Vec<_>>()
                .join(" ");
            let written_names: Vec<&str> =
                written.iter().filter_map(|e| e.tag.as_deref()).collect();
            let missing_names: Vec<&str> = missing.iter().map(|op| op.name.as_str()).collect();
            let landed = if written_names.is_empty() {
                "no tags landed".to_string()
            } else {
                format!("tags landed on {} ({})", entry_id, written_names.join(", "))
            };
            return Err(refuse(
                "memory_tag_not_recorded",
                format!(
                    "entry {entry_id} was recorded but {landed}; {} was not recorded; nothing was rolled back; complete it with `{}`",
                    missing_names.join(", "),
                    completion_command(
                        &format!("cort memory tag {entry_id}"),
                        &completion,
                        project,
                        scope,
                    )
                ),
                json!({
                    "id": entry_id,
                    "tags_written": written_names,
                    "tags_missing": missing_names,
                }),
            ));
        }
        written.push(event);
    }
    Ok(written)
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
        None,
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
    act_inner(root, ledger, verb, id, release, note, None, scope, None)
}

/// `cort memory promote <id> --parent <parent-id>` (2b §3.1): the 1a `promote` with a
/// parent applied after it, sequenced — every check (promotability, parent target,
/// cycle/depth) runs before the first write, so a refused parent writes neither event;
/// a failed second write is the named partial commit `memory_parent_not_recorded`.
pub fn promote_parent_scoped(
    root: &Path,
    id: &str,
    parent: &str,
    note: Option<String>,
    harness: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    act_inner(
        root,
        &Ledger::open()?,
        Verb::Promote,
        id,
        Release::default(),
        note,
        harness,
        scope,
        Some(parent),
    )
}

pub fn promote_parent_with(
    root: &Path,
    ledger: &Ledger,
    id: &str,
    parent: &str,
    note: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    act_inner(
        root,
        ledger,
        Verb::Promote,
        id,
        Release::default(),
        note,
        None,
        scope,
        Some(parent),
    )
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
    promote_parent: Option<&str>,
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
    // promote --parent (§3.1/§3.3): the parent target is checked here, with every other
    // check, before the first write — a refused parent writes neither event.
    let parent_target = match promote_parent {
        Some(raw) if verb == Verb::Promote => Some(check_parent_target(&loaded, entry, raw)?),
        _ => None,
    };
    let at = stamp(loaded.now, &loaded.events, Some(&entry.id));
    let mut event = new_event(kind, Some(&entry.id), at, harness.clone());
    event.superseded_by = superseded_by;
    event.quote = release.quote;
    event.note = note.clone();
    write_event(ledger, &project, &event)?;
    if let Some(target) = &parent_target {
        // The parent second, after the promote landed (§3.1): parent-first could strand
        // a pointer on an entry whose promote a race refused. The two writes are not one
        // transaction, so a failed second write is the named partial commit — the entry
        // ends promoted-but-parentless, never rolled back, with the completing command
        // named. The parent event targets this same entry id (promotion changes only
        // its tier), so it can never name a missing entry.
        let mut so_far = loaded.events.clone();
        so_far.push(event.clone());
        let at_parent = stamp(loaded.now, &so_far, Some(&entry.id));
        let mut parent_event = new_event_with(
            Kind::Parent,
            Some(&entry.id),
            at_parent,
            harness,
            Some(target),
            None,
            None,
        );
        parent_event.note = note;
        if write_event(ledger, &project, &parent_event).is_err() {
            // The completing command binds the namespace this invocation resolved to
            // (the shared `completion_command` builder): `--scope global` / the explicit
            // `--project <stored-id>` verbatim, bare for the caller's project.
            let completing = completion_command(
                &format!("cort memory parent {} {target}", entry.id),
                "",
                &project,
                &scope,
            );
            return Err(refuse(
                "memory_parent_not_recorded",
                format!(
                    "promoted {id} but its parent {target} was not recorded; nothing was rolled back; complete it with `{completing}`",
                    id = entry.id
                ),
                json!({"id": entry.id, "promoted": true, "parent_written": false}),
            ));
        }
        let out = json!({
            "outcome": verb.outcome(),
            "entry": entry_snapshot(&loaded, entry, &[event.clone(), parent_event.clone()]),
            "event": serde_json::to_value(&event).unwrap_or(Value::Null),
            "events": [
                serde_json::to_value(&event).unwrap_or(Value::Null),
                serde_json::to_value(&parent_event).unwrap_or(Value::Null),
            ],
        });
        return Ok(with_unreadable(out, loaded.unreadable));
    }
    let out = json!({
        "outcome": verb.outcome(),
        "entry": entry_after(&loaded, entry, &event),
        "event": serde_json::to_value(&event).unwrap_or(Value::Null),
    });
    Ok(with_unreadable(out, loaded.unreadable))
}

/// Load the bound component and refuse on a lifecycle-off namespace, as every tier verb
/// does (§3: `memory_lifecycle_off` via `off_error`, naming the bound switch command).
fn load_enabled(
    root: &Path,
    ledger: &Ledger,
    scope: &Scope,
) -> Result<(String, Loaded), LedgerError> {
    let project = resolve_scope(root, scope)?;
    let loaded = load(ledger, &project)?;
    if !loaded.view.enabled {
        let global =
            scope.global || scope.project.as_deref() == Some(crate::memory_store::global_project());
        return Err(off_error(global));
    }
    Ok((project, loaded))
}

/// The entry's state in an enabled view, or the same no-state message the tier verbs use.
fn entry_state(loaded: &Loaded, entry: &MemoryEntry) -> Result<State, LedgerError> {
    loaded
        .view
        .state_of(&entry.id)
        .ok_or_else(|| LedgerError::Message(format!("{} has no lifecycle state", entry.id)))
}

/// `cort memory parent <id> <parent-id>` / `--none` (2b §3.1, D4): set or clear the
/// declared parent. Setting the pointer already declared (or clearing one already
/// clear) is `unchanged`: nothing written, `--note` not recorded, said in the answer.
pub fn set_parent_scoped(
    root: &Path,
    id: &str,
    parent: Option<&str>,
    note: Option<String>,
    harness: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    set_parent_inner(root, &Ledger::open()?, id, parent, note, harness, scope)
}

pub fn set_parent_with(
    root: &Path,
    ledger: &Ledger,
    id: &str,
    parent: Option<&str>,
    note: Option<String>,
) -> Result<Value, LedgerError> {
    set_parent_with_scope(root, ledger, id, parent, note, Scope::default())
}

pub fn set_parent_with_scope(
    root: &Path,
    ledger: &Ledger,
    id: &str,
    parent: Option<&str>,
    note: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    set_parent_inner(root, ledger, id, parent, note, None, scope)
}

fn set_parent_inner(
    root: &Path,
    ledger: &Ledger,
    id: &str,
    parent: Option<&str>,
    note: Option<String>,
    harness: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    check_note(note.as_deref())?;
    let (project, loaded) = load_enabled(root, ledger, &scope)?;
    let entry = find_active(&loaded.data, id)?;
    let state = entry_state(&loaded, entry)?;
    allowed_or_refuse(entry, state, Kind::Parent)?;
    let declared = loaded
        .view
        .entries
        .get(&entry.id)
        .and_then(|s| s.parent.clone());
    // An `unchanged` parent answer: no event, and a `--note` is said not to be recorded
    // (the switch's precedent).
    let unchanged = |message: &str| {
        let mut out = json!({
            "outcome": "unchanged",
            "entry": entry_snapshot(&loaded, entry, &[]),
        });
        if note.is_some() {
            out["note_recorded"] = json!(false);
            out["message"] = json!(message);
        }
        with_unreadable(out, loaded.unreadable)
    };
    let (target, outcome) = match parent {
        None => {
            if declared.is_none() {
                return Ok(unchanged(
                    "no parent is declared; nothing was written, so --note was not recorded",
                ));
            }
            (None, "parent_cleared")
        }
        Some(raw) => {
            let target = check_parent_target(&loaded, entry, raw)?;
            if declared.as_deref() == Some(target.as_str()) {
                return Ok(unchanged(
                    "the declared parent already stands there; nothing was written, so --note was not recorded",
                ));
            }
            (Some(target), "parent_set")
        }
    };
    let at = stamp(loaded.now, &loaded.events, Some(&entry.id));
    let mut event = new_event_with(
        Kind::Parent,
        Some(&entry.id),
        at,
        harness,
        target.as_deref(),
        None,
        None,
    );
    event.note = note;
    write_event(ledger, &project, &event)?;
    let out = json!({
        "outcome": outcome,
        "entry": entry_snapshot(&loaded, entry, &[event.clone()]),
        "event": serde_json::to_value(&event).unwrap_or(Value::Null),
    });
    Ok(with_unreadable(out, loaded.unreadable))
}

/// `cort memory tag <id> <name>=<value>... --remove <name>...` (2b §3.1): one call may
/// set and remove together; every name is validated together before any write, and one
/// event is written per name that actually changes (delta per name, D1).
pub fn tag_scoped(
    root: &Path,
    id: &str,
    sets: &[String],
    removes: &[String],
    note: Option<String>,
    harness: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    tag_inner(
        root,
        &Ledger::open()?,
        id,
        sets,
        removes,
        note,
        harness,
        scope,
    )
}

pub fn tag_with(
    root: &Path,
    ledger: &Ledger,
    id: &str,
    sets: &[String],
    removes: &[String],
    note: Option<String>,
) -> Result<Value, LedgerError> {
    tag_with_scope(root, ledger, id, sets, removes, note, Scope::default())
}

pub fn tag_with_scope(
    root: &Path,
    ledger: &Ledger,
    id: &str,
    sets: &[String],
    removes: &[String],
    note: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    tag_inner(root, ledger, id, sets, removes, note, None, scope)
}

#[allow(clippy::too_many_arguments)]
fn tag_inner(
    root: &Path,
    ledger: &Ledger,
    id: &str,
    sets: &[String],
    removes: &[String],
    note: Option<String>,
    harness: Option<String>,
    scope: Scope,
) -> Result<Value, LedgerError> {
    // Answerable from the arguments alone (like `--note`): every name validated, caps
    // and reserved names refused, duplicates refused — before any round trip, so a
    // refused call writes nothing on any name.
    check_note(note.as_deref())?;
    if sets.is_empty() && removes.is_empty() {
        return Err(tag_refuse(
            "memory_tag_invalid",
            "tag needs at least one <name>=<value> or --remove <name>; nothing was written",
            json!({}),
        ));
    }
    let mut ops: Vec<TagOp> = Vec::with_capacity(sets.len() + removes.len());
    for raw in sets {
        ops.push(parse_tag_set(raw)?);
    }
    for raw in removes {
        ops.push(parse_tag_remove(raw)?);
    }
    validate_tag_ops(&ops)?;
    let (project, loaded) = load_enabled(root, ledger, &scope)?;
    let entry = find_active(&loaded.data, id)?;
    let state = entry_state(&loaded, entry)?;
    allowed_or_refuse(entry, state, Kind::Tag)?;
    let standing: std::collections::BTreeMap<String, String> = loaded
        .view
        .entries
        .get(&entry.id)
        .map(|s| s.tags.clone())
        .unwrap_or_default();
    // One event per name that actually changes: setting the pair that already stands,
    // or removing a name the entry does not carry, changes nothing for that name.
    let changed: Vec<&TagOp> = ops
        .iter()
        .filter(|op| match &op.value {
            Some(value) => standing.get(&op.name) != Some(value),
            None => standing.contains_key(&op.name),
        })
        .collect();
    let tags_set = changed.iter().filter(|op| op.value.is_some()).count();
    let tags_removed = changed.len() - tags_set;
    if changed.is_empty() {
        let mut out = json!({
            "outcome": "unchanged",
            "tags_set": 0,
            "tags_removed": 0,
            "entry": entry_snapshot(&loaded, entry, &[]),
            "events": [],
        });
        if note.is_some() {
            out["note_recorded"] = json!(false);
            out["message"] =
                json!("no tag changes; nothing was written, so --note was not recorded");
        }
        return Ok(with_unreadable(out, loaded.unreadable));
    }
    let outcome = if tags_set > 0 { "tagged" } else { "untagged" };
    let mut written: Vec<LifecycleEvent> = Vec::new();
    for op in &changed {
        let mut so_far = loaded.events.clone();
        so_far.extend(written.iter().cloned());
        let at = stamp(loaded.now, &so_far, Some(&entry.id));
        let mut event = new_event_with(
            Kind::Tag,
            Some(&entry.id),
            at,
            harness.clone(),
            None,
            Some(&op.name),
            op.value.as_deref(),
        );
        event.note = note.clone();
        match write_event(ledger, &project, &event) {
            Ok(()) => written.push(event),
            // A first-event failure wrote nothing: the checked-write error stands as
            // itself. A later failure after some names landed is a named partial
            // commit (§3.1's shape): the landed names stay, the missing ones are named
            // with the idempotent completing command.
            Err(error) if written.is_empty() => return Err(error),
            Err(_) => {
                let missing: Vec<&TagOp> = changed[written.len()..].to_vec();
                let completion = missing
                    .iter()
                    .map(|op| match &op.value {
                        Some(value) => format!("{}={value}", op.name),
                        None => format!("--remove {}", op.name),
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let written_names: Vec<&str> =
                    written.iter().filter_map(|e| e.tag.as_deref()).collect();
                let missing_names: Vec<&str> = missing.iter().map(|op| op.name.as_str()).collect();
                return Err(refuse(
                    "memory_tag_not_recorded",
                    format!(
                        "tags landed on {} ({}) but {} was not recorded; nothing was rolled back; complete it with `{}`",
                        entry.id,
                        written_names.join(", "),
                        missing_names.join(", "),
                        completion_command(
                            &format!("cort memory tag {}", entry.id),
                            &completion,
                            &project,
                            &scope,
                        )
                    ),
                    json!({
                        "id": entry.id,
                        "tags_written": written_names,
                        "tags_missing": missing_names,
                    }),
                ));
            }
        }
    }
    let out = json!({
        "outcome": outcome,
        "tags_set": tags_set,
        "tags_removed": tags_removed,
        "entry": entry_snapshot(&loaded, entry, &written),
        "events": written
            .iter()
            .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
            .collect::<Vec<_>>(),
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

/// Which namespaces `cort memory review` lists: the whole system — every enumerated component
/// folded once (`Caller`, the default, generalised from #20 t5's caller+global merge by 2c t4;
/// see `review_with_scope`), or the global namespace alone (`Global`, the `--scope global`
/// filter).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReviewScope {
    #[default]
    Caller,
    Global,
}

/// One due item before scoring: the rendered JSON beside the entry and its fold state, so
/// `memory_strength` (the one scoring owner, §3) can add score, `last_activity` and the
/// candidacy flag from the same trail in one place.
struct DueItem {
    due_at: i128,
    item: Value,
    entry: MemoryEntry,
    state_entry: crate::memory_lifecycle::EntryState,
}

/// One component's review, before the merge: counts over its fold (what-if when disabled and
/// counted that way), its due items when it contributes to the queue, and its `--all` sections.
struct ComponentReview {
    projects: Vec<String>,
    enabled: bool,
    epoch_ns: Option<i128>,
    counts: serde_json::Map<String, Value>,
    due: Vec<DueItem>,
    hidden: Vec<Value>,
    superseded: Vec<Value>,
    orphans: Vec<Value>,
    parentless: Vec<Value>,
    unreadable: usize,
    what_if: bool,
    included: bool,
}

/// What is due for review, and how to settle each item. Read-only. A project whose lifecycle is
/// off answers `lifecycle: "off"` with a what-if: the fold with the epoch set to `now_ns` and
/// every existing event applied, which is what `cort memory lifecycle on` would place today.
///
/// Whole-system since 2c t4 (spec §7): the default scope enumerates every namespace in
/// `project_memory` ∪ `project_memory_lifecycle` plus the caller's project, groups them into
/// alias components and folds each once, so every due entry appears exactly once across the
/// ledger. Enabled components contribute dues; a disabled non-caller component contributes
/// none (its what-if tally rides in `counts_by_project`), while the caller's own component
/// keeps the what-if behaviour above. A component whose ledger fails to decode is isolated in
/// `unreadable_components` — unless it is the caller's own, which fails the review exactly as
/// the caller-scoped review did. The global namespace is its own component: items labelled
/// `scope: "global"` with `origin_project` and `--scope global` commands, counted in
/// `globals_due` when it holds entries. `ReviewScope::Global` lists the global component alone,
/// its off state keeping the caller's what-if posture for the named namespace.
///
/// Pre-freeze (A3, spec §4.2/§5.2): the queue merges in the one 1a `(due_at, id)` order and the
/// score never orders it; each due item carries its unmeasured `score`, `last_activity_utc`,
/// the told-apart `last_used_utc`/`last_hit_utc` channels when they fired, and the
/// `forgetting_candidate` flag — long time-due or short-term-expired long-quiet (#31),
/// plus the activity veto, computed by
/// `memory_strength` with `theta: None`, so a recently hit/used entry is present but flagged
/// not-a-candidate. Use rows are read only for due entries (§7.2's bound) and counted in
/// `use_rows_read`; nothing is written. The SessionStart weekend line is unchanged (§7.3):
/// it still counts caller + global only.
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
    let anchor = match scope {
        ReviewScope::Global => global_id.to_string(),
        ReviewScope::Caller => project(root)?,
    };
    let components = ledger.read_review_components(&anchor)?;
    let recorded_utc = |entry: &MemoryEntry| {
        crate::memory_tiers::parse_recorded_ns(&entry.recorded_at).map(crate::memory_tiers::utc_iso)
    };

    let mut reviews: Vec<ComponentReview> = Vec::new();
    let mut unreadable_components: Vec<Value> = Vec::new();
    let mut counts_by_project = serde_json::Map::new();
    let mut globals_due: Option<usize> = None;

    for component in components {
        // The display representative: the anchor's own id for the anchor component, else the
        // smallest member (the global partition's only member is `GLOBAL_PROJECT` itself).
        let representative = if component.projects.iter().any(|p| p == &anchor) {
            anchor.clone()
        } else {
            component
                .projects
                .iter()
                .min()
                .cloned()
                .unwrap_or_else(|| component.representative.clone())
        };
        let is_anchor = component.projects.iter().any(|p| p == &anchor);
        let is_global = component.projects.iter().any(|p| p == global_id);
        if scope == ReviewScope::Global && !is_global {
            continue;
        }
        let data = match component.data {
            Ok(data) => data,
            Err(message) => {
                // Decode isolation (§7.1 step 1): a foreign component never aborts the
                // review; the anchor component (caller's own, or the named global namespace)
                // still does, exactly as a caller-scoped read of it would today.
                if is_anchor {
                    return Err(LedgerError::Message(message));
                }
                let first_line = message.lines().next().unwrap_or(&message).to_string();
                unreadable_components.push(json!({
                    "project": representative,
                    "projects": component.projects,
                    "error": first_line,
                }));
                counts_by_project.insert(
                    representative,
                    json!({
                        "projects": component.projects,
                        "unreadable": true,
                        "error": first_line,
                    }),
                );
                continue;
            }
        };
        let mut view = fold(
            &data.ledger,
            data.events.clone(),
            data.unreadable,
            now_ns,
            None,
        );
        let enabled = view.enabled;
        // Included in the queue: the anchor component always (its what-if when off), every
        // other component only when enabled (§7.1 step 3). A disabled non-anchor component is
        // still folded under the what-if epoch so `counts_by_project` can tally it.
        let included = is_anchor || enabled;
        let what_if = !enabled && is_anchor;
        if !enabled {
            view = fold(
                &data.ledger,
                data.events,
                data.unreadable,
                now_ns,
                Some(now_ns),
            );
        }
        let entries = active_entries(&data.ledger);
        let mut counts = serde_json::Map::new();
        for state in STATES {
            let n = entries
                .iter()
                .filter(|e| view.entries.get(&e.id).is_some_and(|s| s.state == state))
                .count();
            counts.insert(state.as_str().to_string(), json!(n));
        }
        counts_by_project.insert(
            representative.clone(),
            json!({
                "projects": component.projects,
                "enabled": enabled,
                "what_if": !enabled,
                "entries": data.ledger.entries.len(),
                "lifecycle_unreadable": data.unreadable,
                "counts": counts.clone(),
            }),
        );
        let stored_project = |id: &str| {
            data.entry_projects
                .get(id)
                .cloned()
                .unwrap_or_else(|| representative.clone())
        };
        let mut due: Vec<DueItem> = Vec::new();
        if included {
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
            due = due_raw
                .iter()
                .map(|(due_at, entry, state)| {
                    let stored = stored_project(&entry.id);
                    // §6.5: bare commands inside the caller's component, `--scope global` for
                    // globals, `--project <stored-id>` verbatim for every other component —
                    // runnable as printed from any project.
                    let suffix = if is_global {
                        " --scope global".to_string()
                    } else if is_anchor {
                        String::new()
                    } else {
                        format!(" --project {stored}")
                    };
                    let mut item = json!({
                        "id": entry.id,
                        "key": entry.key,
                        "claim": entry.claim,
                        "state": state.as_str(),
                        "mentions_user": mentions_user(&entry.key, &entry.claim),
                        "id_ref": id_ref(&data.ledger, &entry.id),
                        "project": stored,
                        "commands": if enabled {
                            commands(&id_ref(&data.ledger, &entry.id), entry, *state, &suffix)
                        } else {
                            Vec::new()
                        },
                    });
                    if is_global {
                        item["scope"] = json!("global");
                        if let Some(origin) = &entry.origin_project {
                            item["origin_project"] = json!(origin);
                        }
                    }
                    if let Some(at) = recorded_utc(entry) {
                        item["recorded_at_utc"] = json!(at);
                    }
                    if *due_at != i128::MAX {
                        item["due_at_utc"] = json!(crate::memory_tiers::utc_iso(*due_at));
                    }
                    // 2b §5.3: a due item names its effective parent's key when one exists —
                    // the reviewer settling a short-term expiry sees the subtree it would
                    // promote into. The settling commands stay bare; review does not
                    // reorganise the tree.
                    if let Some(parent_id) =
                        crate::memory_lifecycle::effective_parent(&view, &data.ledger, &entry.id)
                    {
                        if let Some(parent_key) = data
                            .ledger
                            .entries
                            .iter()
                            .find(|e| e.id == parent_id)
                            .map(|e| e.key.clone())
                        {
                            item["parent"] = json!(parent_key);
                        }
                    }
                    let state_entry = view.entries.get(&entry.id).cloned().unwrap_or(
                        crate::memory_lifecycle::EntryState {
                            state: *state,
                            due_at_ns: Some(*due_at),
                            history: Vec::new(),
                            parent: None,
                            tags: Default::default(),
                        },
                    );
                    DueItem {
                        due_at: *due_at,
                        item,
                        entry: (*entry).clone(),
                        state_entry,
                    }
                })
                .collect();
        }
        let (mut hidden, mut superseded, mut orphans, mut parentless) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        if all && included {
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
                    let mut item = json!({"id": entry.id, "id_ref": id_ref(&data.ledger, &entry.id), "key": entry.key, "state": s.state.as_str(), "project": stored_project(&entry.id)});
                    if is_global {
                        item["scope"] = json!("global");
                        if let Some(origin) = &entry.origin_project {
                            item["origin_project"] = json!(origin);
                        }
                    }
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
                    let mut item =
                        json!({"id": id, "events": events.len(), "project": representative});
                    if is_global {
                        item["scope"] = json!("global");
                    }
                    item
                })
                .collect::<Vec<_>>();
            orphans = view
                .orphans
                .iter()
                .map(|e| {
                    let mut orphan =
                        json!({"id": e.id, "kind": kind_name(e.kind), "project": representative});
                    if is_global {
                        orphan["scope"] = json!("global");
                    }
                    if let Some(entry) = &e.entry {
                        orphan["entry"] = json!(entry);
                    }
                    orphan
                })
                .collect::<Vec<_>>();
            // 2b §5.3: `parentless` — visible, active entries with a declared parent but no
            // visible ancestor (§2.3 walk finds none). Distinct from `orphans` (events naming
            // an entry the ledger lacks, §10 contradiction 3): a hidden parentless entry is
            // already under `hidden` and never here, and a superseded one has no entry state.
            let mut parentless_entries: Vec<&MemoryEntry> = entries
                .iter()
                .copied()
                .filter(|e| {
                    let Some(s) = view.entries.get(&e.id) else {
                        return false;
                    };
                    !s.state.is_hidden()
                        && s.parent.is_some()
                        && crate::memory_lifecycle::effective_parent(&view, &data.ledger, &e.id)
                            .is_none()
                })
                .collect();
            parentless_entries.sort_by(|a, b| a.id.cmp(&b.id));
            parentless = parentless_entries
                .iter()
                .filter_map(|entry| {
                    let s = view.entries.get(&entry.id)?;
                    let declared = s.parent.clone()?;
                    let mut item = json!({
                        "id": entry.id,
                        "id_ref": id_ref(&data.ledger, &entry.id),
                        "key": entry.key,
                        "state": s.state.as_str(),
                        "declared_parent": declared,
                        "declared_parent_ref": id_ref(&data.ledger, &declared),
                        "project": stored_project(&entry.id),
                    });
                    if is_global {
                        item["scope"] = json!("global");
                        if let Some(origin) = &entry.origin_project {
                            item["origin_project"] = json!(origin);
                        }
                    }
                    Some(item)
                })
                .collect::<Vec<_>>();
        }
        if is_global && (scope == ReviewScope::Global || !data.ledger.entries.is_empty()) {
            // The scoped review always names its count; the default review names it when the
            // global namespace holds entries at all (#20 t5's rule, preserved).
            globals_due = Some(due.len());
        }
        reviews.push(ComponentReview {
            projects: component.projects,
            enabled,
            epoch_ns: view.epoch_ns,
            counts,
            due,
            hidden,
            superseded,
            orphans,
            parentless,
            unreadable: data.unreadable,
            what_if,
            included,
        });
    }

    // Bounded use read (§7.2): only the due entries just folded need scores and trails.
    // A failure here fails the review (§3's review posture) — no partial queue as whole.
    let due_ids: Vec<String> = reviews
        .iter()
        .flat_map(|r| r.due.iter().map(|d| d.entry.id.clone()))
        .collect();
    let raw_use = ledger.read_use_rows(&due_ids)?;
    let use_rows_read = raw_use.len();
    let use_refs: Vec<UseRow<'_>> = raw_use
        .iter()
        .map(|(entry, day, kind)| UseRow { entry, day, kind })
        .collect();
    let (decoded, use_unreadable) = decode_use_rows(&use_refs);
    let mut trails: std::collections::HashMap<String, Vec<DecodedUse>> =
        std::collections::HashMap::new();
    for row in decoded {
        trails.entry(row.entry.clone()).or_default().push(row);
    }
    let empty_trail: Vec<DecodedUse> = Vec::new();
    let mut candidates = 0usize;
    for review in &mut reviews {
        for due_item in &mut review.due {
            let trail = trails.get(&due_item.entry.id).unwrap_or(&empty_trail);
            let scored = strength(trail, now_ns);
            due_item.item["score"] = json!(scored.score);
            due_item.item["score_basis"] = json!(scored.score_basis.as_str());
            if let Some(last) = last_activity(&due_item.entry, &due_item.state_entry, trail, now_ns)
            {
                due_item.item["last_activity_utc"] = json!(crate::memory_tiers::utc_iso(last));
            }
            if let Some(last_use) = scored.last_use_ns {
                due_item.item["last_used_utc"] = json!(crate::memory_tiers::utc_iso(last_use));
            }
            if let Some(last_hit) = scored.last_hit_ns {
                due_item.item["last_hit_utc"] = json!(crate::memory_tiers::utc_iso(last_hit));
            }
            // A3: theta stays inert pre-freeze — long time-due or short-term-expired
            // long-quiet (#31), plus the activity veto only.
            let candidate = is_forgetting_candidate(
                &due_item.entry,
                &due_item.state_entry,
                trail,
                now_ns,
                None,
            );
            if candidate {
                candidates += 1;
            }
            due_item.item["forgetting_candidate"] = json!(candidate);
        }
    }

    // The anchor component speaks for the top-level lifecycle/epoch, as the caller's project
    // did before whole-system review (and the global namespace does under `--scope global`).
    let (anchor_enabled, anchor_epoch_ns, anchor_what_if) = {
        let anchor_review = reviews
            .iter()
            .find(|r| r.projects.iter().any(|p| p == &anchor))
            .expect("the anchor namespace is always enumerated");
        (
            anchor_review.enabled,
            anchor_review.epoch_ns,
            anchor_review.what_if,
        )
    };
    let mut counts = serde_json::Map::new();
    for state in STATES {
        counts.insert(state.as_str().to_string(), json!(0));
    }
    let mut merged_due: Vec<(i128, Value)> = Vec::new();
    let mut hidden: Vec<Value> = Vec::new();
    let mut superseded: Vec<Value> = Vec::new();
    let mut orphans: Vec<Value> = Vec::new();
    let mut parentless: Vec<Value> = Vec::new();
    let mut lifecycle_unreadable = 0usize;
    for review in reviews {
        if !review.included {
            continue;
        }
        for state in STATES {
            let key = state.as_str();
            let current = counts[key].as_u64().unwrap_or(0);
            let add = review.counts[key].as_u64().unwrap_or(0);
            counts[key] = json!(current + add);
        }
        merged_due.extend(review.due.into_iter().map(|d| (d.due_at, d.item)));
        hidden.extend(review.hidden);
        superseded.extend(review.superseded);
        orphans.extend(review.orphans);
        parentless.extend(review.parentless);
        lifecycle_unreadable += review.unreadable;
    }
    // One queue, one order (A3): 1a `(due_at, id)` across every included component; the score
    // is display-only pre-freeze and never reorders this.
    merged_due.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1["id"].as_str().cmp(&b.1["id"].as_str()))
    });
    hidden.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    superseded.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    orphans.sort_by(|a, b| {
        a["id"]
            .as_str()
            .cmp(&b["id"].as_str())
            .then_with(|| a["kind"].as_str().cmp(&b["kind"].as_str()))
    });
    parentless.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let items: Vec<Value> = merged_due.into_iter().map(|(_, item)| item).collect();
    let components_folded = counts_by_project
        .values()
        .filter(|v| v.get("unreadable").is_none())
        .count();
    let mut out = json!({
        "lifecycle": if anchor_enabled { "on" } else { "off" },
        "epoch_utc": anchor_epoch_ns.map(crate::memory_tiers::utc_iso),
        "counts": counts,
        "items": items,
        "score_basis": crate::memory_strength::SCORE_BASIS_UNMEASURED,
        "use_rows_read": use_rows_read,
        "candidates": candidates,
        "components": components_folded,
        "counts_by_project": counts_by_project,
    });
    if scope == ReviewScope::Global {
        out["scope"] = json!("global");
    }
    if let Some(due) = globals_due {
        out["globals_due"] = json!(due);
    }
    if use_unreadable > 0 {
        out["use_unreadable"] = json!(use_unreadable);
    }
    if !unreadable_components.is_empty() {
        out["unreadable_components"] = json!(unreadable_components);
    }
    if anchor_what_if {
        out["what_if"] = json!(
            "epoch = now: what `cort memory lifecycle on` would place today; nothing is switched on or written"
        );
    }
    if all {
        out["hidden"] = json!(hidden);
        out["superseded"] = json!(superseded);
        out["orphans"] = json!(orphans);
        out["parentless"] = json!(parentless);
    }
    Ok(with_unreadable(out, lifecycle_unreadable))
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
/// (`<id>`, `<the user's words>`) an entry that mentions the user needs filled in. The caller
/// passes the binding suffix whole (§6.5): bare inside the caller's component, `--scope global`
/// for globals, `--project <stored-id>` verbatim for every other component — runnable as
/// printed from any project.
fn commands(id8: &str, entry: &MemoryEntry, state: State, suffix: &str) -> Vec<String> {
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
    if let Some(n) = report["use_unreadable"].as_u64().filter(|n| *n > 0) {
        out.push_str(&format!(" use_unreadable={n}"));
    }
    // Pre-freeze (A3, §4.2): the placeholder score's basis rides the lean header exactly as
    // `lifecycle_unreadable` does, so a lean reader cannot mistake it for a reading.
    if report["score_basis"] == SCORE_BASIS_UNMEASURED {
        out.push_str(" score_basis=unmeasured");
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
    // 2b §5.3: one line per parentless entry, five fields — the definition guarantees a
    // declared parent, so no field can be empty.
    for p in report["parentless"].as_array().into_iter().flatten() {
        let fields = [
            "parentless".to_string(),
            text(p, "id_ref"),
            text(p, "state"),
            text(p, "key"),
            text(p, "declared_parent_ref"),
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
    } else if verb == "parent" {
        // 2b §3.3: `parent_set <id> <state> <parent-id>`, `-` when no parent stands.
        let entry = &payload["entry"];
        format!(
            "{outcome} {} {} {}",
            lean_field(entry["id"].as_str().unwrap_or("")),
            lean_field(entry["state"].as_str().unwrap_or("")),
            lean_field(entry["parent"].as_str().unwrap_or("-"))
        )
    } else if verb == "tag" {
        // 2b §3.3: `tagged <id> <state> <set> <removed>` — both counts always.
        let entry = &payload["entry"];
        format!(
            "{outcome} {} {} {} {}",
            lean_field(entry["id"].as_str().unwrap_or("")),
            lean_field(entry["state"].as_str().unwrap_or("")),
            payload["tags_set"].as_u64().unwrap_or(0),
            payload["tags_removed"].as_u64().unwrap_or(0)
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

    /// 2b §4.2: filter parsing shares the write side's name validation (trim, lowercase,
    /// caps, whitespace/control refusals) with the reserved refusal lifted — derived names
    /// are what a filter matches — and its value rules minus the 64-byte write cap (a
    /// `source=` value is a path). Empty name/value are refused `memory_tag_invalid`.
    #[test]
    fn parse_tag_filters_shares_write_validation_and_allows_derived_names() {
        let ok = parse_tag_filters(&[
            "Area=Deploy".to_string(),
            "env".to_string(),
            "machine=test-machine".to_string(),
            "source=docs/a/long/path/decision.md".to_string(),
            "harness".to_string(),
            "note=a b".to_string(),
        ])
        .unwrap();
        assert_eq!(
            ok.iter()
                .map(|f| (f.name.as_str(), f.value.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("area", Some("Deploy")),
                ("env", None),
                ("machine", Some("test-machine")),
                ("source", Some("docs/a/long/path/decision.md")),
                ("harness", None),
                ("note", Some("a b")),
            ]
        );
        for raw in ["=x", "a=", "a b=1", "a b", ""] {
            let err = parse_tag_filters(&[raw.to_string()]).unwrap_err();
            assert!(
                matches!(
                    err,
                    LedgerError::Refused {
                        code: "memory_tag_invalid",
                        ..
                    }
                ),
                "{raw:?}: {err:?}"
            );
        }
        // The write side still refuses the reserved names the filter side allows.
        assert!(matches!(
            parse_tag_set("machine=x"),
            Err(LedgerError::Refused {
                code: "memory_tag_reserved",
                ..
            })
        ));
    }

    /// The completing command a partial commit names binds the namespace the entry
    /// lives in, at every site that shares this builder (`record --tag`, the `tag`
    /// verb, and `promote --parent`): `--scope global` on the global namespace, the
    /// explicit `--project <stored-id>` verbatim, and bare for the caller's project.
    #[test]
    fn completion_command_binds_scope() {
        let global = crate::memory_store::global_project();
        let global_scope = Scope {
            project: None,
            global: true,
        };
        assert_eq!(
            completion_command("cort memory tag e1", "area=deploy", global, &global_scope),
            "cort memory tag e1 --scope global area=deploy"
        );
        assert_eq!(
            completion_command("cort memory parent e1 p1", "", global, &global_scope),
            "cort memory parent e1 p1 --scope global"
        );
        // An explicit `--project <GLOBAL_PROJECT>` is the global namespace, so it
        // prints the sugar, as `review`'s settling commands do.
        let explicit_global = Scope {
            project: Some(global.to_string()),
            global: false,
        };
        assert_eq!(binding_suffix(global, &explicit_global), " --scope global");
        let foreign = "b".repeat(64);
        let foreign_scope = Scope {
            project: Some(foreign.clone()),
            global: false,
        };
        assert_eq!(
            completion_command(
                "cort memory tag e1",
                "--remove env",
                &foreign,
                &foreign_scope
            ),
            format!("cort memory tag e1 --project {foreign} --remove env")
        );
        assert_eq!(
            completion_command("cort memory parent e1 p1", "", &foreign, &foreign_scope),
            format!("cort memory parent e1 p1 --project {foreign}")
        );
        // The caller's own project stays bare, byte-identical to the unbound form.
        assert_eq!(
            completion_command(
                "cort memory tag e1",
                "--remove env",
                "some-project",
                &Scope::default()
            ),
            "cort memory tag e1 --remove env"
        );
        assert_eq!(
            completion_command(
                "cort memory parent e1 p1",
                "",
                "some-project",
                &Scope::default()
            ),
            "cort memory parent e1 p1"
        );
    }

    /// 2b §1/S8 digest framing, both halves: the new kinds' payload segments keep
    /// same-nanosecond events distinct, and every 1a kind's id is byte-identical to
    /// the pre-2b framing (`kind \0 entry \0 machine \0 recorded_at`), so no
    /// already-written event id is reinterpreted.
    #[test]
    fn digest_framing_distinguishes_new_kinds_and_keeps_1a_ids() {
        let at = 1_700_000_000_000_000_000i128;
        let a1 = new_event_with(
            Kind::Tag,
            Some("entry1"),
            at,
            None,
            None,
            Some("a"),
            Some("1"),
        );
        let b2 = new_event_with(
            Kind::Tag,
            Some("entry1"),
            at,
            None,
            None,
            Some("b"),
            Some("2"),
        );
        assert_ne!(a1.id, b2.id, "same-nanosecond tag events mint distinct ids");
        let remove = new_event_with(Kind::Tag, Some("entry1"), at, None, None, Some("a"), None);
        assert_ne!(
            a1.id, remove.id,
            "set-vs-remove of one name at one instant differ"
        );
        let empty_value = new_event_with(
            Kind::Tag,
            Some("entry1"),
            at,
            None,
            None,
            Some("a"),
            Some(""),
        );
        assert_ne!(
            remove.id, empty_value.id,
            "absence never aliases a present value"
        );
        let set_parent = new_event_with(
            Kind::Parent,
            Some("entry1"),
            at,
            None,
            Some("parent9"),
            None,
            None,
        );
        let clear_parent = new_event_with(Kind::Parent, Some("entry1"), at, None, None, None, None);
        assert_ne!(set_parent.id, clear_parent.id);
        assert_eq!(set_parent.parent.as_deref(), Some("parent9"));
        assert_eq!(clear_parent.parent, None);
        assert_eq!(a1.tag.as_deref(), Some("a"));
        assert_eq!(a1.value.as_deref(), Some("1"));
        assert_eq!(remove.value, None);
        // Back-compat: a 1a-kind event id computed the old way is unchanged.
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
            assert_eq!(event.parent, None);
            assert_eq!(event.tag, None);
            assert_eq!(event.value, None);
        }
    }
}
