//! Pure fold of the shared lifecycle table over the ledger (issue #11, phase 1a).
//!
//! Nothing here touches storage: events, the ledger and the clock go in, a `LifecycleView` comes
//! out. Style follows `remind.rs`: an unknown kind from a newer build decodes and changes nothing.

use crate::memory::{active_entries, MemoryEntry, MemoryLedger};
use crate::memory_tiers::{
    parse_recorded_ns, place, Placement, Tier, FORGETTING_NS, SHORT_TERM_NS,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    On,
    Off,
    Promote,
    Archive,
    Drop,
    Restore,
    Wrong,
    Parent,
    Tag,
    /// A kind written by a newer cort: kept in its entry's history (or the orphans), changes
    /// nothing.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleEvent {
    pub id: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub recorded_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// 2b (§1): the declared parent id on a `parent` event; absent (or JSON `null`) clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// 2b (§1): the tag name on a `tag` event (stored lowercased at write time, §3.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// 2b (§1): the tag value on a `tag` event; absent (or `null`) removes the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

pub fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::On => "on",
        Kind::Off => "off",
        Kind::Promote => "promote",
        Kind::Archive => "archive",
        Kind::Drop => "drop",
        Kind::Restore => "restore",
        Kind::Wrong => "wrong",
        Kind::Parent => "parent",
        Kind::Tag => "tag",
        Kind::Unknown => "unknown",
    }
}

const KNOWN_KINDS: [&str; 9] = [
    "on", "off", "promote", "archive", "drop", "restore", "wrong", "parent", "tag",
];

/// 2b §2.2's depth cap, one wording everywhere: no entry may have more than 16 ancestors.
/// Ratified under spec §10/D6 by t5's measurement (2026-12-14, i51149R3050, read-only
/// against the shared TursoDB): recursive walks of 128 generated edges and of a synthetic
/// 32-edge tree-shaped traversal ran clean (33 server rows for the latter), so a 16-ancestor
/// bound sits far below any engine limit — it is a product cap, not a performance-derived
/// one, ratified as a stated guess with this revisit trigger: a real declared depth
/// approaching the cap (12+ ancestors observed), or the tree statement's rows_read
/// regressing. The same measurement froze the SQL-side stop at `memory_search::TREE_DEPTH`.
pub const MAX_ANCESTORS: usize = 16;

enum Row {
    Event(Box<LifecycleEvent>),
    Unreadable,
    /// A newer build's row we cannot even place: it could change nothing, so it is not counted.
    Ignored,
}

fn classify(body: &str) -> Row {
    let value = serde_json::from_str::<serde_json::Value>(body).ok();
    let future_kind = value
        .as_ref()
        .and_then(|v| v.get("kind"))
        .and_then(|k| k.as_str())
        .is_some_and(|k| !KNOWN_KINDS.contains(&k));
    if let (true, Some(value)) = (future_kind, value.as_ref()) {
        let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
        return match (text("id"), text("recorded_at")) {
            (Some(id), Some(recorded_at)) if parse_recorded_ns(&recorded_at).is_some() => {
                Row::Event(Box::new(LifecycleEvent {
                    id,
                    kind: Kind::Unknown,
                    entry: text("entry"),
                    superseded_by: None,
                    quote: None,
                    note: None,
                    recorded_at,
                    recorded_machine: text("recorded_machine"),
                    recorded_machine_source: text("recorded_machine_source"),
                    harness: text("harness"),
                    parent: None,
                    tag: None,
                    value: None,
                }))
            }
            _ => Row::Ignored,
        };
    }
    match serde_json::from_str::<LifecycleEvent>(body) {
        Ok(event)
            if time_of(&event).is_some()
                && has_required_entry(&event)
                && new_fields_typed(&event) =>
        {
            Row::Event(Box::new(event))
        }
        _ => Row::Unreadable,
    }
}

/// 2b §1's typed decode for the new fields, the fold half of the canonical SQL screen:
/// a `parent` row only when `$.parent` is absent, JSON `null`, or a non-empty string
/// (serde already refuses a non-string); a `tag` row only when `$.tag` is a non-empty
/// string and `$.value` is absent, `null`, or a string (serde refuses a non-string
/// value, and an empty string is a string). A row failing this is unreadable, exactly
/// like every other malformed known-kind row.
fn new_fields_typed(event: &LifecycleEvent) -> bool {
    match event.kind {
        Kind::Parent => event.parent.as_deref().is_none_or(|p| !p.is_empty()),
        Kind::Tag => event.tag.as_deref().is_some_and(|t| !t.is_empty()),
        _ => true,
    }
}

/// Decode table bodies. A row whose JSON does not parse, whose `recorded_at` is not an in-range
/// integer, or whose known kind (all but `on`/`off`) lacks `entry` is skipped and counted. A kind
/// this build does not know decodes as `Unknown` when it carries a usable `id` and `recorded_at`,
/// and is otherwise skipped without counting.
pub fn decode_rows(bodies: &[String]) -> (Vec<LifecycleEvent>, usize) {
    let mut events = Vec::new();
    let mut unreadable = 0;
    for body in bodies {
        match classify(body) {
            Row::Event(event) => events.push(*event),
            Row::Unreadable => unreadable += 1,
            Row::Ignored => {}
        }
    }
    (events, unreadable)
}

fn has_required_entry(event: &LifecycleEvent) -> bool {
    matches!(event.kind, Kind::On | Kind::Off | Kind::Unknown) || event.entry.is_some()
}

fn time_of(event: &LifecycleEvent) -> Option<i128> {
    parse_recorded_ns(&event.recorded_at)
}

/// The transition table: which events a state accepts. One table, used by `apply`.
pub fn allowed(state: State) -> &'static [Kind] {
    match state {
        State::ShortTerm | State::ShortTermExpired => &[
            Kind::Promote,
            Kind::Drop,
            Kind::Archive,
            Kind::Wrong,
            Kind::Parent,
            Kind::Tag,
        ],
        State::LongTerm | State::ForgettingCandidate => {
            &[Kind::Archive, Kind::Wrong, Kind::Parent, Kind::Tag]
        }
        // 2b §2.1: neither new kind is allowed in a hidden state, so an event landing
        // there is inert and the declared parent/tags freeze at their hide-time values.
        State::Archived | State::Dropped => &[Kind::Restore, Kind::Wrong],
        State::Wrong => &[Kind::Restore],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    ShortTerm,
    ShortTermExpired,
    LongTerm,
    ForgettingCandidate,
    Archived,
    Dropped,
    Wrong,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ShortTerm => "short_term",
            Self::ShortTermExpired => "short_term_expired",
            Self::LongTerm => "long_term",
            Self::ForgettingCandidate => "forgetting_candidate",
            Self::Archived => "archived",
            Self::Dropped => "dropped",
            Self::Wrong => "wrong",
        }
    }

    /// The inverse of `as_str`.
    pub fn parse(s: &str) -> Option<State> {
        Some(match s {
            "short_term" => Self::ShortTerm,
            "short_term_expired" => Self::ShortTermExpired,
            "long_term" => Self::LongTerm,
            "forgetting_candidate" => Self::ForgettingCandidate,
            "archived" => Self::Archived,
            "dropped" => Self::Dropped,
            "wrong" => Self::Wrong,
            _ => return None,
        })
    }

    pub fn is_hidden(self) -> bool {
        matches!(self, Self::Archived | Self::Dropped | Self::Wrong)
    }

    pub fn is_due(self) -> bool {
        matches!(self, Self::ShortTermExpired | Self::ForgettingCandidate)
    }
}

#[derive(Clone, Debug)]
pub struct EntryState {
    pub state: State,
    pub due_at_ns: Option<i128>,
    pub history: Vec<LifecycleEvent>,
    /// 2b §2.1: the declared parent — the latest applied `parent` event's id verbatim
    /// (superseded or not; supersession is §2.3's read-time derivation, never a fold
    /// rewrite), `None` when cleared or never set. "Applied" is §2.2's global pass.
    pub parent: Option<String>,
    /// 2b §2.1: the entry's user tags after folding every applied `tag` event
    /// (latest per name wins; a removal deletes the name).
    pub tags: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct LifecycleView {
    pub enabled: bool,
    pub epoch_ns: Option<i128>,
    pub entries: HashMap<String, EntryState>,
    pub superseded: Vec<(String, Vec<LifecycleEvent>)>,
    pub orphans: Vec<LifecycleEvent>,
    pub unreadable: usize,
}

impl LifecycleView {
    /// `None` when the project is not enabled (even if `entries` was filled by an epoch override).
    pub fn state_of(&self, id: &str) -> Option<State> {
        if !self.enabled {
            return None;
        }
        self.entries.get(id).map(|e| e.state)
    }
}

#[derive(Clone, Copy)]
enum Base {
    Short {
        expires: i128,
    },
    /// `None` when `recorded_at` did not parse: long-term, never due.
    Long {
        last: Option<i128>,
    },
}

#[derive(Clone, Copy)]
struct Running {
    base: Base,
    hidden: Option<State>,
}

fn initial(entry: &MemoryEntry, epoch_ns: i128, now_ns: i128) -> Running {
    let base = match parse_recorded_ns(&entry.recorded_at) {
        None => Base::Long { last: None },
        Some(recorded) => {
            let Placement {
                tier,
                expires_at_ns,
                ..
            } = place(recorded, epoch_ns, now_ns);
            match (tier, expires_at_ns) {
                (Tier::Short, Some(expires)) => Base::Short { expires },
                _ => Base::Long {
                    last: Some(recorded),
                },
            }
        }
    };
    Running { base, hidden: None }
}

fn apply(run: &mut Running, kind: Kind, at: i128) {
    let (state, _) = derive(*run, at);
    if !allowed(state).contains(&kind) {
        return;
    }
    match kind {
        Kind::Promote => run.base = Base::Long { last: Some(at) },
        Kind::Drop => run.hidden = Some(State::Dropped),
        Kind::Archive => run.hidden = Some(State::Archived),
        Kind::Wrong => run.hidden = Some(State::Wrong),
        Kind::Restore => {
            run.hidden = None;
            run.base = match run.base {
                Base::Short { .. } => Base::Short {
                    expires: at.saturating_add(SHORT_TERM_NS),
                },
                Base::Long { .. } => Base::Long { last: Some(at) },
            };
        }
        // Parent/Tag change no lifecycle state: the fold applies them beside `apply`
        // (tags in the per-entry loop, parents in the §2.2 global pass), each behind
        // this same `allowed` gate.
        Kind::Parent | Kind::Tag => {}
        _ => {}
    }
}

fn derive(run: Running, now_ns: i128) -> (State, Option<i128>) {
    if let Some(hidden) = run.hidden {
        return (hidden, None);
    }
    match run.base {
        Base::Short { expires } => {
            let state = if now_ns >= expires {
                State::ShortTermExpired
            } else {
                State::ShortTerm
            };
            (state, Some(expires))
        }
        Base::Long { last: None } => (State::LongTerm, None),
        Base::Long { last: Some(last) } => {
            let due = last.saturating_add(FORGETTING_NS);
            let state = if due <= now_ns {
                State::ForgettingCandidate
            } else {
                State::LongTerm
            };
            (state, Some(due))
        }
    }
}

/// Follow `supersedes`/`resolves` from `id` to the entry that is active now (a -> b -> c names
/// c): itself when `id` is already active in the ledger, `None` when `id` is absent from the
/// ledger being read or the chain dead-ends. The one successor walk (2b §2.3 step 1):
/// `lifecycle_store`'s write verbs and the fold's own walks share it, so they cannot disagree
/// about what a superseded id names.
pub fn active_successor(data: &MemoryLedger, id: &str) -> Option<String> {
    let active = active_entries(data);
    if !data.entries.iter().any(|e| e.id == id) {
        return None;
    }
    let mut current = id.to_string();
    // A chain cannot be longer than the ledger; the bound only stops a malformed cycle.
    for _ in 0..=data.entries.len() {
        if active.iter().any(|e| e.id == current) {
            return Some(current);
        }
        let next = data.entries.iter().find(|e| {
            e.supersedes.as_deref() == Some(current.as_str()) || e.resolves.contains(&current)
        })?;
        current = next.id.clone();
    }
    None
}

/// Why a candidate `child -> parent` link is refused, with the ancestor chain the walk
/// found (resolved ids in walk order; a cycle's chain ends at the child it closes on).
/// The write verbs (2b §3.2) name these apart — `memory_parent_cycle` for a cycle,
/// `memory_parent_invalid` for depth — while the fold's §2.2 pass only needs refused-or-not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParentRefusal {
    Cycle(Vec<String>),
    Depth(Vec<String>),
}

/// 2b §3.2's write-time walk, shared with the fold's §2.2 pass: from `parent`, following
/// supersession successors at each step before the declared parent built so far, the walk
/// refuses when it reaches `child` (a cycle) or meets a 17th ancestor (the child would
/// have more than [`MAX_ANCESTORS`] ancestors). A parent absent from the ledger counts as
/// one ancestor and ends the walk: nothing beyond it is known, and it cannot reach the
/// child. A loop among the ancestors that never reaches the child is not a refusal — it
/// cannot be followed further, and the built-so-far invariant makes it unreachable on a
/// whole-ledger fold (belt-and-braces termination, as §2.3 asks of read walks).
pub fn parent_link_refusal(
    declared: &HashMap<String, Option<String>>,
    ledger: &MemoryLedger,
    child: &str,
    parent: &str,
) -> Option<ParentRefusal> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut cur = parent.to_string();
    let mut chain: Vec<String> = Vec::new();
    loop {
        let resolved = active_successor(ledger, &cur).unwrap_or_else(|| cur.clone());
        if resolved == child {
            chain.push(resolved);
            return Some(ParentRefusal::Cycle(chain));
        }
        if !visited.insert(resolved.clone()) {
            return None;
        }
        chain.push(resolved.clone());
        if chain.len() > MAX_ANCESTORS {
            return Some(ParentRefusal::Depth(chain));
        }
        cur = declared.get(&resolved).and_then(|p| p.clone())?;
    }
}

fn parent_event_refused(
    declared: &HashMap<String, Option<String>>,
    ledger: &MemoryLedger,
    child: &str,
    parent: &str,
) -> bool {
    parent_link_refusal(declared, ledger, child, parent).is_some()
}

/// The effective parent of `id` (2b §2.3): nearest visible ancestor, derived at read time
/// from the declared map — never written. Starting from the entry's declared parent, at
/// most [`MAX_ANCESTORS`] ancestors are followed, with a visited set (seeded with `id`
/// itself, so a self-parent — refused by the fold pass, but reachable in a subset or
/// what-if read — never names itself): each step first follows the supersession chain to
/// its active successor (a successor absent from this ledger stops the walk, claiming
/// nothing beyond it), then, when that entry is hidden or has no state in this view, moves
/// to its declared parent. The first visible entry — active with a state that is not
/// hidden — is the effective parent.
pub fn effective_parent(view: &LifecycleView, ledger: &MemoryLedger, id: &str) -> Option<String> {
    let mut cur = view.entries.get(id)?.parent.clone()?;
    let mut visited: HashSet<String> = HashSet::from([id.to_string()]);
    for _ in 0..MAX_ANCESTORS {
        let resolved = active_successor(ledger, &cur)?;
        if !visited.insert(resolved.clone()) {
            return None;
        }
        match view.entries.get(&resolved) {
            Some(s) if !s.state.is_hidden() => return Some(resolved),
            Some(s) => cur = s.parent.clone()?,
            None => return None,
        }
    }
    None
}

/// 2b §4.3's canonical-disagreement check for a search trip's display fold: true when the
/// §2.3 walk from `id` stops at a declared parent a lifecycle row names but `ledger` (the
/// answer ∪ tree reading) does not contain — the SQL canonical screen and the client fold
/// disagreed about that parent row (a `+`-prefixed `recorded_at` parses in
/// `parse_recorded_ns` but is not digits-only), or the tree statement's depth stop cut the
/// chain. The trip then resends wide (§4.3). A walk that ends at a visible ancestor, runs
/// out of declared parents, loops, or starts from an entry with no folded state (disabled
/// project, superseded in this reading) claims nothing and is not a disagreement.
pub(crate) fn walk_stops_at_missing_parent(
    view: &LifecycleView,
    ledger: &MemoryLedger,
    id: &str,
) -> bool {
    let Some(state) = view.entries.get(id) else {
        return false;
    };
    let Some(mut cur) = state.parent.clone() else {
        return false;
    };
    let mut visited: HashSet<String> = HashSet::from([id.to_string()]);
    for _ in 0..MAX_ANCESTORS {
        if !ledger.entries.iter().any(|e| e.id == cur) {
            return true;
        }
        let Some(resolved) = active_successor(ledger, &cur) else {
            return false;
        };
        if !visited.insert(resolved.clone()) {
            return false;
        }
        match view.entries.get(&resolved) {
            Some(s) if !s.state.is_hidden() => return false,
            Some(s) => {
                let Some(next) = s.parent.clone() else {
                    return false;
                };
                cur = next;
            }
            None => return false,
        }
    }
    false
}

/// One `--tag` recall filter (2b §4.2): a bare `name` (`value: None`, the entry must carry
/// the name) or `name=value` (exact value, byte-for-byte after the stored form). `name` is the
/// lowercased stored form the write-side validation in `lifecycle_store` produces; parsing
/// lives there (`parse_tag_filters`, the single implementation), matching lives here — the one
/// fold owner decides what matched, for user tags and derived tags alike.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagFilter {
    pub name: String,
    pub value: Option<String>,
}

impl TagFilter {
    /// The flag's argument as given (modulo the parser's trim/lowercase): `name` or
    /// `name=value`, for `keys_next` to carry through (§4.2).
    pub fn render(&self) -> String {
        match &self.value {
            Some(value) => format!("{}={value}", self.name),
            None => self.name.clone(),
        }
    }
}

/// Whether `entry` carries every filter (AND, §4.2 D2) — the one tag-matching decision,
/// called by the search path (pool cut and the stage-2 resend decision, §4.1.3), the
/// whole-ledger path, and the eval selectors, so nothing can disagree about what matched.
///
/// A user tag reads the fold's frozen set for the entry (`view.entries`): absent on a
/// disabled project (no states are populated there, §2.1) and under `None` view, and present
/// with its hide-time values on a hidden entry, so `--all` keeps hidden entries filterable
/// by the tags they froze with. The derived names never read the fold: `machine` is
/// `recorded_machine` (present and non-empty), `source` is the cited file, present only
/// when the entry is sourced — `!unsourced && !source.is_empty()`, so an unsourced entry's
/// synthetic `.cort-unsourced/{id}` path (§4.2, rev2 S5) matches no `source` filter — and
/// `harness` is reserved-but-unmatched (no harness field exists on an entry to derive from,
/// §10.1). Derived tags work on a disabled project; user tags do not.
pub fn tag_matches(
    view: Option<&LifecycleView>,
    entry: &MemoryEntry,
    filters: &[TagFilter],
) -> bool {
    filters.iter().all(|filter| {
        let derived: Option<Option<&str>> = match filter.name.as_str() {
            "machine" => Some(entry.recorded_machine.as_deref().filter(|m| !m.is_empty())),
            "source" => Some(
                (!entry.unsourced && !entry.source.is_empty()).then_some(entry.source.as_str()),
            ),
            // Reserved against a future harness stamp; nothing carries one today.
            "harness" => return false,
            _ => None,
        };
        match derived {
            Some(present) => match (&filter.value, present) {
                (None, present) => present.is_some(),
                (Some(value), Some(actual)) => actual == value,
                (Some(_), None) => false,
            },
            None => {
                let tags = view.and_then(|v| v.entries.get(&entry.id)).map(|s| &s.tags);
                match (tags, &filter.value) {
                    (Some(tags), None) => tags.contains_key(&filter.name),
                    (Some(tags), Some(value)) => tags.get(&filter.name) == Some(value),
                    _ => false,
                }
            }
        }
    })
}

/// Fold `events` over the active entries of `ledger` at `now_ns`. With `epoch_override` the states
/// are computed from that epoch even when the project is disabled; `enabled` still reports the
/// real switch.
pub fn fold(
    ledger: &MemoryLedger,
    events: Vec<LifecycleEvent>,
    unreadable: usize,
    now_ns: i128,
    epoch_override: Option<i128>,
) -> LifecycleView {
    let mut ordered: Vec<(i128, LifecycleEvent)> = events
        .into_iter()
        .filter_map(|e| time_of(&e).map(|t| (t, e)))
        .collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));

    let mut enabled = false;
    let mut run_epoch: Option<i128> = None;
    for (at, event) in &ordered {
        match event.kind {
            Kind::On if !enabled => {
                enabled = true;
                run_epoch = Some(*at);
            }
            Kind::Off => {
                enabled = false;
                run_epoch = None;
            }
            _ => {}
        }
    }
    let epoch_ns = epoch_override.or(run_epoch);

    let active = active_entries(ledger);
    let active_ids: HashSet<&str> = active.iter().map(|e| e.id.as_str()).collect();
    let ledger_ids: HashSet<&str> = ledger.entries.iter().map(|e| e.id.as_str()).collect();

    let mut per_entry: HashMap<String, Vec<(i128, LifecycleEvent)>> = HashMap::new();
    let mut superseded: HashMap<String, Vec<LifecycleEvent>> = HashMap::new();
    let mut orphans = Vec::new();
    for (at, event) in ordered {
        if matches!(event.kind, Kind::On | Kind::Off) {
            continue;
        }
        match event.entry.clone() {
            Some(id) if active_ids.contains(id.as_str()) => {
                per_entry.entry(id).or_default().push((at, event))
            }
            Some(id) if ledger_ids.contains(id.as_str()) => {
                superseded.entry(id).or_default().push(event)
            }
            _ => orphans.push(event),
        }
    }
    let mut superseded: Vec<(String, Vec<LifecycleEvent>)> = superseded.into_iter().collect();
    superseded.sort_by(|a, b| a.0.cmp(&b.0));

    let mut entries = HashMap::new();
    if let Some(epoch) = epoch_ns {
        // `parent` candidates that passed the per-entry `allowed` gate, replayed in global
        // fold order by the §2.2 pass below; `tag` events apply here, behind the same gate.
        let mut parent_candidates: Vec<(i128, String, String, Option<String>)> = Vec::new();
        for entry in active {
            let mut run = initial(entry, epoch, now_ns);
            let mut history = Vec::new();
            let mut tags: BTreeMap<String, String> = BTreeMap::new();
            for (at, event) in per_entry.remove(&entry.id).unwrap_or_default() {
                if allowed(derive(run, at).0).contains(&event.kind) {
                    match event.kind {
                        Kind::Tag => {
                            if let Some(name) = &event.tag {
                                match &event.value {
                                    Some(value) => {
                                        tags.insert(name.clone(), value.clone());
                                    }
                                    None => {
                                        tags.remove(name);
                                    }
                                }
                            }
                        }
                        Kind::Parent => parent_candidates.push((
                            at,
                            event.id.clone(),
                            entry.id.clone(),
                            event.parent.clone(),
                        )),
                        _ => {}
                    }
                }
                apply(&mut run, event.kind, at);
                history.push(event);
            }
            let (state, due_at_ns) = derive(run, now_ns);
            entries.insert(
                entry.id.clone(),
                EntryState {
                    state,
                    due_at_ns,
                    history,
                    parent: None,
                    tags,
                },
            );
        }
        // 2b §2.2's global parent pass: every applied `parent` event in fold order
        // (recorded_at, then id), against the declared map built so far. An event that
        // would close a cycle — through supersession successors, §2.2's example — or
        // exceed the depth cap is skipped, inert history in the child's history; a
        // clearing event always applies here (its `allowed` check already happened
        // above). The pass records `parent` verbatim, superseded id or not.
        parent_candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut declared: HashMap<String, Option<String>> = HashMap::new();
        for (_, _, child, parent) in parent_candidates {
            match &parent {
                None => {
                    declared.insert(child, None);
                }
                Some(p) if !parent_event_refused(&declared, ledger, &child, p) => {
                    declared.insert(child, parent);
                }
                Some(_) => {}
            }
        }
        for (id, state) in &mut entries {
            if let Some(p) = declared.get(id) {
                state.parent = p.clone();
            }
        }
    }
    LifecycleView {
        enabled,
        epoch_ns,
        entries,
        superseded,
        orphans,
        unreadable,
    }
}

/// `recorded_at` for a new event: `max(now, latest relevant event + 1 ns)`. Relevant means the
/// events on `entry`, or the switch (`on`/`off`) events when `entry` is `None`.
pub fn stamp(now_ns: i128, events: &[LifecycleEvent], entry: Option<&str>) -> i128 {
    events
        .iter()
        .filter(|e| match entry {
            Some(id) => e.entry.as_deref() == Some(id),
            None => matches!(e.kind, Kind::On | Kind::Off),
        })
        .filter_map(time_of)
        .max()
        .map_or(now_ns, |latest| now_ns.max(latest.saturating_add(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_parse_round_trips_as_str() {
        for s in [
            State::ShortTerm,
            State::ShortTermExpired,
            State::LongTerm,
            State::ForgettingCandidate,
            State::Archived,
            State::Dropped,
            State::Wrong,
        ] {
            assert_eq!(State::parse(s.as_str()), Some(s));
        }
        assert_eq!(State::parse("nope"), None);
    }

    const DAY: i128 = crate::memory_tiers::DAY_NS;
    const EPOCH: i128 = 1_000_000 * 1_000_000_000;

    fn entry(id: &str, recorded_at: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            key: format!("key-{id}"),
            claim: "claim".to_string(),
            source: String::new(),
            source_line: 0,
            source_sha256: String::new(),
            unsourced: true,
            source_line_sha256: None,
            recorded_at: recorded_at.to_string(),
            supersedes: None,
            resolves: Vec::new(),
            recorded_machine: None,
            recorded_machine_source: None,
            origin_project: None,
            origin_entry: None,
            waiting_until: None,
        }
    }

    fn ledger(entries: Vec<MemoryEntry>) -> MemoryLedger {
        MemoryLedger {
            entries,
            ..MemoryLedger::default()
        }
    }

    fn ev(id: &str, kind: Kind, entry: Option<&str>, at: i128) -> LifecycleEvent {
        LifecycleEvent {
            id: id.to_string(),
            kind,
            entry: entry.map(str::to_string),
            superseded_by: None,
            quote: None,
            note: None,
            recorded_at: at.to_string(),
            recorded_machine: None,
            recorded_machine_source: None,
            harness: None,
            parent: None,
            tag: None,
            value: None,
        }
    }

    fn on(id: &str, at: i128) -> LifecycleEvent {
        ev(id, Kind::On, None, at)
    }

    fn parent_ev(id: &str, child: &str, parent: Option<&str>, at: i128) -> LifecycleEvent {
        let mut e = ev(id, Kind::Parent, Some(child), at);
        e.parent = parent.map(str::to_string);
        e
    }

    fn tag_ev(id: &str, entry: &str, name: &str, value: Option<&str>, at: i128) -> LifecycleEvent {
        let mut e = ev(id, Kind::Tag, Some(entry), at);
        e.tag = Some(name.to_string());
        e.value = value.map(str::to_string);
        e
    }

    fn state(view: &LifecycleView, id: &str) -> State {
        view.entries[id].state
    }

    #[test]
    fn no_switch_is_disabled() {
        let l = ledger(vec![entry("x", &EPOCH.to_string())]);
        let view = fold(&l, vec![], 0, EPOCH, None);
        assert!(!view.enabled);
        assert_eq!(view.epoch_ns, None);
        assert_eq!(view.state_of("x"), None);
        assert!(view.entries.is_empty());
    }

    #[test]
    fn off_after_on_disables() {
        let l = ledger(vec![entry("x", &EPOCH.to_string())]);
        let events = vec![on("o1", EPOCH), ev("o2", Kind::Off, None, EPOCH + DAY)];
        let view = fold(&l, events, 0, EPOCH + 2 * DAY, None);
        assert!(!view.enabled);
        assert_eq!(view.state_of("x"), None);
        assert_eq!(view.epoch_ns, None);
        assert!(view.entries.is_empty());
    }

    #[test]
    fn epoch_is_on_that_began_current_run() {
        let l = ledger(vec![]);
        let v = fold(&l, vec![on("a", 10), on("b", 20)], 0, 100, None);
        assert!(v.enabled);
        assert_eq!(v.epoch_ns, Some(10));
        let events = vec![on("a", 10), ev("b", Kind::Off, None, 20), on("c", 30)];
        let v = fold(&l, events, 0, 100, None);
        assert_eq!(v.epoch_ns, Some(30));
    }

    #[test]
    fn earlier_run_events_still_apply() {
        let l = ledger(vec![entry("x", &EPOCH.to_string())]);
        let events = vec![
            on("o1", EPOCH),
            ev("a1", Kind::Archive, Some("x"), EPOCH + DAY),
            ev("o2", Kind::Off, None, EPOCH + 2 * DAY),
            on("o3", EPOCH + 3 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 4 * DAY, None);
        assert!(view.enabled);
        assert_eq!(state(&view, "x"), State::Archived);
    }

    #[test]
    fn promote_short_to_long() {
        let l = ledger(vec![entry("x", &(EPOCH + DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("p", Kind::Promote, Some("x"), EPOCH + 2 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        let s = &view.entries["x"];
        assert_eq!(s.state, State::LongTerm);
        assert_eq!(s.due_at_ns, Some(EPOCH + 2 * DAY + 60 * DAY));
        assert_eq!(s.history.len(), 1);
    }

    #[test]
    fn drop_short_hides() {
        let l = ledger(vec![entry("x", &(EPOCH + DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("d", Kind::Drop, Some("x"), EPOCH + 2 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        assert_eq!(state(&view, "x"), State::Dropped);
        assert!(state(&view, "x").is_hidden());
        assert_eq!(view.entries["x"].due_at_ns, None);
    }

    #[test]
    fn archive_long_hides() {
        let l = ledger(vec![entry("x", &(EPOCH - 30 * DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("x"), EPOCH + DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        assert_eq!(state(&view, "x"), State::Archived);
    }

    #[test]
    fn restore_archived_long_refreshes_activity() {
        let l = ledger(vec![entry("x", &(EPOCH - 30 * DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("x"), EPOCH + DAY),
            ev("r", Kind::Restore, Some("x"), EPOCH + 2 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        let s = &view.entries["x"];
        assert_eq!(s.state, State::LongTerm);
        assert_eq!(s.due_at_ns, Some(EPOCH + 2 * DAY + 60 * DAY));
    }

    #[test]
    fn restore_dropped_short_expires_seven_days_later() {
        let l = ledger(vec![entry("x", &(EPOCH + DAY / 2).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("d", Kind::Drop, Some("x"), EPOCH + DAY),
            ev("r", Kind::Restore, Some("x"), EPOCH + 2 * DAY),
        ];
        let expiry = EPOCH + 9 * DAY;
        let before = fold(&l, events.clone(), 0, expiry - 1, None);
        assert_eq!(state(&before, "x"), State::ShortTerm);
        assert_eq!(before.entries["x"].due_at_ns, Some(expiry));
        let at = fold(&l, events, 0, expiry, None);
        assert_eq!(state(&at, "x"), State::ShortTermExpired);
        assert!(state(&at, "x").is_due());
    }

    #[test]
    fn not_allowed_event_is_inert() {
        let l = ledger(vec![entry("x", &(EPOCH - 30 * DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("p", Kind::Promote, Some("x"), EPOCH + DAY),
            ev("d", Kind::Drop, Some("x"), EPOCH + 2 * DAY),
            ev("r", Kind::Restore, Some("x"), EPOCH + 3 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 4 * DAY, None);
        let s = &view.entries["x"];
        assert_eq!(s.state, State::LongTerm);
        assert_eq!(s.due_at_ns, Some(EPOCH - 30 * DAY + 60 * DAY));
        assert_eq!(s.history.len(), 3);
    }

    #[test]
    fn equal_recorded_at_ordered_by_id() {
        let l = ledger(vec![entry("x", &(EPOCH - 30 * DAY).to_string())]);
        let t = EPOCH + DAY;
        let archive_first = vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("x"), t),
            ev("b", Kind::Restore, Some("x"), t),
        ];
        let view = fold(&l, archive_first, 0, t + DAY, None);
        assert_eq!(state(&view, "x"), State::LongTerm);
        let restore_first = vec![
            on("o", EPOCH),
            ev("b", Kind::Archive, Some("x"), t),
            ev("a", Kind::Restore, Some("x"), t),
        ];
        let view = fold(&l, restore_first, 0, t + DAY, None);
        assert_eq!(state(&view, "x"), State::Archived);
    }

    #[test]
    fn unknown_kind_changes_nothing() {
        let l = ledger(vec![entry("x", &(EPOCH - 30 * DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("u", Kind::Unknown, Some("x"), EPOCH + DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 2 * DAY, None);
        let s = &view.entries["x"];
        assert_eq!(s.state, State::LongTerm);
        assert_eq!(s.due_at_ns, Some(EPOCH - 30 * DAY + 60 * DAY));
        assert_eq!(s.history.len(), 1);
    }

    #[test]
    fn orphan_event_listed() {
        let l = ledger(vec![entry("x", &EPOCH.to_string())]);
        let events = vec![on("o", EPOCH), ev("a", Kind::Archive, Some("nope"), EPOCH)];
        let view = fold(&l, events, 0, EPOCH + DAY, None);
        assert_eq!(view.orphans.len(), 1);
        assert_eq!(view.orphans[0].id, "a");
        assert!(view.superseded.is_empty());
    }

    #[test]
    fn event_on_superseded_entry_listed_as_superseded() {
        let mut new = entry("new", &(EPOCH + DAY).to_string());
        new.supersedes = Some("old".to_string());
        let l = ledger(vec![entry("old", &EPOCH.to_string()), new]);
        let events = vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("old"), EPOCH + 2 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        assert!(!view.entries.contains_key("old"));
        assert_eq!(state(&view, "new"), State::ShortTerm);
        assert_eq!(view.superseded.len(), 1);
        assert_eq!(view.superseded[0].0, "old");
        assert_eq!(view.superseded[0].1[0].id, "a");
        assert!(view.orphans.is_empty());
    }

    #[test]
    fn decode_skips_and_counts_bad_rows() {
        let bodies: Vec<String> = [
            r#"{"id":"e1","kind":"on","recorded_at":"100"}"#,
            "not json",
            r#"{"id":"e2","kind":"archive","recorded_at":"200"}"#,
            r#"{"id":"e3","kind":"archive","entry":"x","recorded_at":"300"}"#,
            r#"{"id":"e4","kind":"merge","entry":"x","recorded_at":"400"}"#,
            r#"{"id":"e5","kind":"on","recorded_at":"later"}"#,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (events, unreadable) = decode_rows(&bodies);
        assert_eq!(unreadable, 3);
        let ids: Vec<&str> = events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["e1", "e3", "e4"]);
        assert_eq!(events[2].kind, Kind::Unknown);
        assert_eq!(kind_name(Kind::Promote), "promote");
        assert_eq!(kind_name(Kind::Unknown), "unknown");
        let view = fold(&ledger(vec![]), events, unreadable, 1000, None);
        assert_eq!(view.unreadable, 3);
        assert!(view.enabled);
    }

    #[test]
    fn unparsed_recorded_at_is_long_term_never_due() {
        let l = ledger(vec![entry("x", "garbage")]);
        let events = vec![on("o", EPOCH)];
        let view = fold(&l, events.clone(), 0, EPOCH + 1000 * DAY, None);
        let s = &view.entries["x"];
        assert_eq!(s.state, State::LongTerm);
        assert_eq!(s.due_at_ns, None);
        assert!(!s.state.is_due());
        let mut with_archive = events;
        with_archive.push(ev("a", Kind::Archive, Some("x"), EPOCH + DAY));
        let view = fold(&l, with_archive, 0, EPOCH + 2 * DAY, None);
        assert_eq!(state(&view, "x"), State::Archived);
    }

    #[test]
    fn placement_boundaries() {
        let l = ledger(vec![
            entry("edge", &(EPOCH - 7 * DAY).to_string()),
            entry("older", &(EPOCH - 7 * DAY - 1).to_string()),
        ]);
        let events = vec![on("o", EPOCH)];
        let expiry = EPOCH + 7 * DAY;
        let before = fold(&l, events.clone(), 0, expiry - 1, None);
        assert_eq!(state(&before, "edge"), State::ShortTerm);
        assert_eq!(before.entries["edge"].due_at_ns, Some(expiry));
        assert_eq!(state(&before, "older"), State::LongTerm);
        let at = fold(&l, events, 0, expiry, None);
        assert_eq!(state(&at, "edge"), State::ShortTermExpired);
    }

    #[test]
    fn forgetting_candidate_at_sixty_days() {
        let rec = EPOCH - 30 * DAY;
        let l = ledger(vec![entry("x", &rec.to_string())]);
        let events = vec![on("o", EPOCH)];
        let due = rec + 60 * DAY;
        let before = fold(&l, events.clone(), 0, due - 1, None);
        assert_eq!(state(&before, "x"), State::LongTerm);
        let at = fold(&l, events, 0, due, None);
        assert_eq!(state(&at, "x"), State::ForgettingCandidate);
        assert!(state(&at, "x").is_due());
        assert_eq!(State::ForgettingCandidate.as_str(), "forgetting_candidate");
    }

    #[test]
    fn epoch_override_computes_states_when_disabled() {
        let l = ledger(vec![entry("x", &EPOCH.to_string())]);
        let view = fold(&l, vec![], 0, EPOCH + 8 * DAY, Some(EPOCH));
        assert!(!view.enabled);
        assert_eq!(view.state_of("x"), None);
        assert_eq!(state(&view, "x"), State::ShortTermExpired);
    }

    #[test]
    fn future_kind_with_odd_fields_is_unknown_not_unreadable() {
        let bodies: Vec<String> = [
            r#"{"id":"e","kind":"merge","entry":["a","b"],"recorded_at":"1"}"#,
            r#"{"kind":"merge","recorded_at":"1"}"#,
            r#"{"id":"f","kind":"merge","recorded_at":"later"}"#,
            r#"{"id":"g","kind":"archive","recorded_at":"1"}"#,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (events, unreadable) = decode_rows(&bodies);
        assert_eq!(unreadable, 1, "only the known-kind row counts");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "e");
        assert_eq!(events[0].kind, Kind::Unknown);
        assert_eq!(events[0].entry, None);
    }

    #[test]
    fn far_future_event_time_is_unreadable() {
        let far = format!("{}", 3_000_000i128 * DAY);
        let bodies = vec![
            format!(r#"{{"id":"a","kind":"on","recorded_at":"{far}"}}"#),
            format!(r#"{{"id":"b","kind":"archive","entry":"x","recorded_at":"{far}"}}"#),
        ];
        let (events, unreadable) = decode_rows(&bodies);
        assert!(events.is_empty());
        assert_eq!(unreadable, 2);
    }

    #[test]
    fn allowed_matches_spec_table() {
        // 2b §2.1: Parent/Tag join exactly the visible states.
        let short = [
            Kind::Promote,
            Kind::Drop,
            Kind::Archive,
            Kind::Wrong,
            Kind::Parent,
            Kind::Tag,
        ];
        assert_eq!(allowed(State::ShortTerm), short);
        assert_eq!(allowed(State::ShortTermExpired), short);
        assert_eq!(
            allowed(State::LongTerm),
            [Kind::Archive, Kind::Wrong, Kind::Parent, Kind::Tag]
        );
        assert_eq!(
            allowed(State::ForgettingCandidate),
            [Kind::Archive, Kind::Wrong, Kind::Parent, Kind::Tag]
        );
        assert_eq!(allowed(State::Archived), [Kind::Restore, Kind::Wrong]);
        assert_eq!(allowed(State::Dropped), [Kind::Restore, Kind::Wrong]);
        assert_eq!(allowed(State::Wrong), [Kind::Restore]);
    }

    #[test]
    fn wrong_hides_from_any_visible_state_and_restore_resumes_the_trail() {
        // Short-term entry: wrong hides it, archive from wrong is inert in the fold,
        // restore brings the short-term base back with a fresh expiry.
        let l = ledger(vec![entry("x", &(EPOCH + DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("w", Kind::Wrong, Some("x"), EPOCH + 2 * DAY),
            ev("a", Kind::Archive, Some("x"), EPOCH + 3 * DAY),
        ];
        let view = fold(&l, events.clone(), 0, EPOCH + 4 * DAY, None);
        let s = &view.entries["x"];
        assert_eq!(s.state, State::Wrong);
        assert!(s.state.is_hidden());
        assert!(!s.state.is_due());
        assert_eq!(s.due_at_ns, None);
        // The pre-wrong trail (the wrong event itself) stays in history.
        assert_eq!(s.history.len(), 2);
        let mut restored = events;
        restored.push(ev("r", Kind::Restore, Some("x"), EPOCH + 5 * DAY));
        let view = fold(&l, restored, 0, EPOCH + 6 * DAY, None);
        assert_eq!(state(&view, "x"), State::ShortTerm);
        assert_eq!(view.entries["x"].due_at_ns, Some(EPOCH + 12 * DAY));
        assert_eq!(view.entries["x"].history.len(), 3);

        // Long-term and archived entries can also be reclassified wrong.
        let l = ledger(vec![entry("y", &(EPOCH - 30 * DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("y"), EPOCH + DAY),
            ev("w", Kind::Wrong, Some("y"), EPOCH + 2 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        assert_eq!(state(&view, "y"), State::Wrong);
    }

    #[test]
    fn wrong_kind_decodes_and_names_itself() {
        let bodies = vec![
            r#"{"id":"w1","kind":"wrong","entry":"x","recorded_at":"100","quote":"no"}"#
                .to_string(),
        ];
        let (events, unreadable) = decode_rows(&bodies);
        assert_eq!(unreadable, 0);
        assert_eq!(events[0].kind, Kind::Wrong);
        assert_eq!(kind_name(Kind::Wrong), "wrong");
    }

    #[test]
    fn events_ordered_by_numeric_time_then_id() {
        let l = ledger(vec![entry("x", &(EPOCH - 30 * DAY).to_string())]);
        // Numeric order: archive@999 then restore@1000 (string order would reverse them).
        // The epoch is set so these tiny times are in range.
        let events = vec![
            on("o", 1),
            ev("r", Kind::Restore, Some("x"), 1000),
            ev("a", Kind::Archive, Some("x"), 999),
        ];
        let view = fold(&l, events, 0, 2000, None);
        let s = &view.entries["x"];
        assert_eq!(s.state, State::LongTerm);
        let order: Vec<&str> = s.history.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(order, ["a", "r"]);
        // Same time: id decides, whatever the Vec order.
        let events = vec![
            on("o", 1),
            ev("z", Kind::Restore, Some("x"), 5),
            ev("m", Kind::Archive, Some("x"), 5),
        ];
        let view = fold(&l, events, 0, 2000, None);
        assert_eq!(state(&view, "x"), State::LongTerm);
    }

    #[test]
    fn epoch_override_wins_when_enabled() {
        let rec = EPOCH + 10 * DAY;
        let l = ledger(vec![entry("x", &rec.to_string())]);
        let events = vec![on("o", EPOCH)];
        // Real epoch EPOCH: recorded after it, short-term.
        let real = fold(&l, events.clone(), 0, rec + DAY, None);
        assert_eq!(state(&real, "x"), State::ShortTerm);
        // Override far later: recorded before override - 7d, long-term.
        let over = EPOCH + 30 * DAY;
        let view = fold(&l, events, 0, rec + DAY, Some(over));
        assert!(view.enabled);
        assert_eq!(view.epoch_ns, Some(over));
        assert_eq!(state(&view, "x"), State::LongTerm);
    }

    #[test]
    fn promote_and_drop_allowed_when_expired() {
        let rec = EPOCH + DAY;
        let l = ledger(vec![
            entry("p", &rec.to_string()),
            entry("d", &rec.to_string()),
        ]);
        let now = EPOCH + 30 * DAY;
        let events = vec![
            on("o", EPOCH),
            ev("e1", Kind::Promote, Some("p"), now - DAY),
            ev("e2", Kind::Drop, Some("d"), now - DAY),
        ];
        let view = fold(&l, events, 0, now, None);
        assert_eq!(state(&view, "p"), State::LongTerm);
        assert_eq!(state(&view, "d"), State::Dropped);
    }

    #[test]
    fn archive_on_dropped_is_inert() {
        let l = ledger(vec![entry("x", &(EPOCH + DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("d", Kind::Drop, Some("x"), EPOCH + 2 * DAY),
            ev("a", Kind::Archive, Some("x"), EPOCH + 3 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 4 * DAY, None);
        assert_eq!(state(&view, "x"), State::Dropped);
        assert_eq!(view.entries["x"].history.len(), 2);
    }

    #[test]
    fn restore_archived_short_term() {
        let l = ledger(vec![entry("x", &(EPOCH + DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("x"), EPOCH + 2 * DAY),
            ev("r", Kind::Restore, Some("x"), EPOCH + 3 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 4 * DAY, None);
        assert_eq!(state(&view, "x"), State::ShortTerm);
        assert_eq!(view.entries["x"].due_at_ns, Some(EPOCH + 10 * DAY));
    }

    #[test]
    fn promote_archive_restore_returns_long() {
        let l = ledger(vec![entry("x", &(EPOCH + DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            ev("p", Kind::Promote, Some("x"), EPOCH + 2 * DAY),
            ev("a", Kind::Archive, Some("x"), EPOCH + 3 * DAY),
            ev("r", Kind::Restore, Some("x"), EPOCH + 4 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 5 * DAY, None);
        assert_eq!(state(&view, "x"), State::LongTerm);
        assert_eq!(view.entries["x"].due_at_ns, Some(EPOCH + 64 * DAY));
    }

    #[test]
    fn resolves_marks_superseded() {
        let mut new = entry("new", &(EPOCH + DAY).to_string());
        new.resolves = vec!["old".to_string()];
        let l = ledger(vec![entry("old", &EPOCH.to_string()), new]);
        let events = vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("old"), EPOCH + 2 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        assert!(!view.entries.contains_key("old"));
        assert_eq!(view.superseded.len(), 1);
        assert_eq!(view.superseded[0].0, "old");
    }

    #[test]
    fn unparsed_entry_restore_counts_as_activity() {
        let l = ledger(vec![entry("x", "garbage")]);
        let events = vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("x"), EPOCH + DAY),
            ev("r", Kind::Restore, Some("x"), EPOCH + 2 * DAY),
        ];
        let due = EPOCH + 2 * DAY + 60 * DAY;
        let before = fold(&l, events.clone(), 0, due - 1, None);
        assert_eq!(state(&before, "x"), State::LongTerm);
        assert_eq!(before.entries["x"].due_at_ns, Some(due));
        let at = fold(&l, events, 0, due, None);
        assert_eq!(state(&at, "x"), State::ForgettingCandidate);
    }

    #[test]
    fn parent_tag_kinds_decode_and_name_themselves() {
        let bodies = vec![
            r#"{"id":"p1","kind":"parent","entry":"x","parent":"y","recorded_at":"100"}"#.to_string(),
            r#"{"id":"p2","kind":"parent","entry":"x","recorded_at":"101"}"#.to_string(),
            r#"{"id":"p3","kind":"parent","entry":"x","parent":null,"recorded_at":"102"}"#.to_string(),
            r#"{"id":"t1","kind":"tag","entry":"x","tag":"area","value":"deploy","recorded_at":"103"}"#
                .to_string(),
            r#"{"id":"t2","kind":"tag","entry":"x","tag":"area","value":null,"recorded_at":"104"}"#
                .to_string(),
        ];
        let (events, unreadable) = decode_rows(&bodies);
        assert_eq!(unreadable, 0);
        assert_eq!(events[0].kind, Kind::Parent);
        assert_eq!(events[0].parent.as_deref(), Some("y"));
        assert_eq!(events[1].parent, None, "absent parent is a clear");
        assert_eq!(events[2].parent, None, "null parent is a clear");
        assert_eq!(events[3].kind, Kind::Tag);
        assert_eq!(events[3].tag.as_deref(), Some("area"));
        assert_eq!(events[3].value.as_deref(), Some("deploy"));
        assert_eq!(events[4].value, None, "null value is a removal");
        assert_eq!(kind_name(Kind::Parent), "parent");
        assert_eq!(kind_name(Kind::Tag), "tag");
    }

    #[test]
    fn malformed_parent_tag_rows_are_unreadable() {
        // §1's canonical typing, fold side: parent absent/null/non-empty string; tag a
        // non-empty string name with value absent/null/string. Serde refuses the
        // non-string fields; the emptiness rules are `new_fields_typed`'s.
        let bodies: Vec<String> = [
            r#"{"id":"p1","kind":"parent","entry":"x","parent":"y","recorded_at":"100"}"#,
            r#"{"id":"p2","kind":"parent","entry":"x","parent":"","recorded_at":"101"}"#,
            r#"{"id":"p3","kind":"parent","entry":"x","parent":5,"recorded_at":"102"}"#,
            r#"{"id":"p4","kind":"parent","entry":"x","recorded_at":"103"}"#,
            r#"{"id":"p5","kind":"parent","entry":"x","parent":null,"recorded_at":"104"}"#,
            r#"{"id":"t1","kind":"tag","entry":"x","tag":"area","value":"deploy","recorded_at":"105"}"#,
            r#"{"id":"t2","kind":"tag","entry":"x","tag":"area","recorded_at":"106"}"#,
            r#"{"id":"t3","kind":"tag","entry":"x","value":"v","recorded_at":"107"}"#,
            r#"{"id":"t4","kind":"tag","entry":"x","tag":"","value":"v","recorded_at":"108"}"#,
            r#"{"id":"t5","kind":"tag","entry":"x","tag":5,"value":"v","recorded_at":"109"}"#,
            r#"{"id":"t6","kind":"tag","entry":"x","tag":"area","value":5,"recorded_at":"110"}"#,
            r#"{"id":"t7","kind":"tag","entry":"x","tag":"area","value":"","recorded_at":"111"}"#,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (events, unreadable) = decode_rows(&bodies);
        let ids: Vec<&str> = events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["p1", "p4", "p5", "t1", "t2", "t7"]);
        assert_eq!(unreadable, 6);
        // A future kind carrying these fields under another name is the old-build shape
        // (a22): Unknown, inert, uncounted, and the new fields are not read.
        let (events, unreadable) = decode_rows(&[
            r#"{"id":"u1","kind":"futureparent","entry":"x","parent":"y","recorded_at":"100"}"#
                .to_string(),
        ]);
        assert_eq!(unreadable, 0);
        assert_eq!(events[0].kind, Kind::Unknown);
        assert_eq!(events[0].parent, None);
    }

    #[test]
    fn tag_fold_latest_per_name_wins_and_removal_clears() {
        let l = ledger(vec![entry("x", &(EPOCH - 30 * DAY).to_string())]);
        let events = vec![
            on("o", EPOCH),
            tag_ev("t1", "x", "area", Some("deploy"), EPOCH + DAY),
            tag_ev("t2", "x", "env", Some("prod"), EPOCH + 2 * DAY),
            tag_ev("t3", "x", "area", Some("staging"), EPOCH + 3 * DAY),
            tag_ev("t4", "x", "env", None, EPOCH + 4 * DAY),
            tag_ev("t5", "x", "nope", None, EPOCH + 5 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 6 * DAY, None);
        let s = &view.entries["x"];
        assert_eq!(
            s.tags,
            BTreeMap::from([("area".to_string(), "staging".to_string())])
        );
        assert_eq!(s.history.len(), 5);
    }

    /// 2b §4.2/a14: `tag_matches` is the one matcher — user tags AND-ed with exact values
    /// (names already lowercased by the parser), derived `machine`/`source` from ledger
    /// fields (an unsourced entry's synthetic `.cort-unsourced/{id}` source matches no
    /// `source` filter, rev2 S5), `harness` reserved-but-unmatched, and a disabled view
    /// carrying no user tags while derived tags still match (§2.1/a21).
    #[test]
    fn tag_matches_user_and_derived_semantics() {
        let mut sourced = entry("s", &(EPOCH - 30 * DAY).to_string());
        sourced.unsourced = false;
        sourced.source = "docs/decision.md".to_string();
        sourced.recorded_machine = Some("test-machine".to_string());
        let mut unsourced = entry("u", &(EPOCH - 30 * DAY).to_string());
        unsourced.recorded_machine = Some("test-machine".to_string());
        unsourced.source = ".cort-unsourced/u".to_string();
        let legacy = entry("l", &(EPOCH - 30 * DAY).to_string());
        let l = ledger(vec![sourced.clone(), unsourced.clone(), legacy.clone()]);
        let events = vec![
            on("o", EPOCH),
            tag_ev("t1", "s", "area", Some("deploy"), EPOCH + DAY),
            tag_ev("t2", "s", "env", Some("prod"), EPOCH + DAY),
            tag_ev("t3", "u", "area", Some("deploy"), EPOCH + DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 2 * DAY, None);
        let f = |name: &str, value: Option<&str>| TagFilter {
            name: name.to_string(),
            value: value.map(str::to_string),
        };
        // User tags: AND, bare presence, exact case-sensitive value.
        assert!(tag_matches(
            Some(&view),
            &sourced,
            &[f("area", Some("deploy")), f("env", Some("prod"))]
        ));
        assert!(!tag_matches(
            Some(&view),
            &unsourced,
            &[f("area", Some("deploy")), f("env", Some("prod"))]
        ));
        assert!(tag_matches(Some(&view), &unsourced, &[f("area", None)]));
        assert!(!tag_matches(
            Some(&view),
            &sourced,
            &[f("area", Some("Deploy"))]
        ));
        assert!(tag_matches(Some(&view), &sourced, &[]));
        // Derived machine: value and bare presence; legacy rows match neither.
        assert!(tag_matches(
            Some(&view),
            &sourced,
            &[f("machine", Some("test-machine"))]
        ));
        assert!(tag_matches(Some(&view), &sourced, &[f("machine", None)]));
        assert!(!tag_matches(Some(&view), &legacy, &[f("machine", None)]));
        assert!(!tag_matches(
            Some(&view),
            &legacy,
            &[f("machine", Some("test-machine"))]
        ));
        // Derived source: sourced only; the unsourced synthetic path never matches.
        assert!(tag_matches(
            Some(&view),
            &sourced,
            &[f("source", Some("docs/decision.md"))]
        ));
        assert!(tag_matches(Some(&view), &sourced, &[f("source", None)]));
        assert!(!tag_matches(Some(&view), &unsourced, &[f("source", None)]));
        assert!(!tag_matches(
            Some(&view),
            &unsourced,
            &[f("source", Some(".cort-unsourced/u"))]
        ));
        assert!(!tag_matches(Some(&view), &legacy, &[f("source", None)]));
        // Harness is reserved-but-unmatched.
        assert!(!tag_matches(Some(&view), &sourced, &[f("harness", None)]));
        assert!(!tag_matches(
            Some(&view),
            &sourced,
            &[f("harness", Some("claude-code"))]
        ));
        // A disabled view (no fold states) matches derived tags only.
        let off = fold(&l, vec![], 0, EPOCH + 2 * DAY, None);
        assert!(!off.enabled && off.entries.is_empty());
        assert!(tag_matches(
            Some(&off),
            &sourced,
            &[f("machine", Some("test-machine"))]
        ));
        assert!(!tag_matches(
            Some(&off),
            &sourced,
            &[f("area", Some("deploy"))]
        ));
        assert!(!tag_matches(None, &sourced, &[f("area", None)]));
        assert!(tag_matches(None, &sourced, &[f("source", None)]));
    }

    #[test]
    fn parent_latest_wins_and_a_clear_unsets_it() {
        let l = ledger(vec![
            entry("c", &(EPOCH - 30 * DAY).to_string()),
            entry("p", &(EPOCH - 30 * DAY).to_string()),
            entry("q", &(EPOCH - 30 * DAY).to_string()),
        ]);
        let events = vec![
            on("o", EPOCH),
            parent_ev("p1", "c", Some("p"), EPOCH + DAY),
            parent_ev("p2", "c", Some("q"), EPOCH + 2 * DAY),
        ];
        let view = fold(&l, events.clone(), 0, EPOCH + 3 * DAY, None);
        assert_eq!(view.entries["c"].parent.as_deref(), Some("q"));
        let mut cleared = events;
        cleared.push(parent_ev("p3", "c", None, EPOCH + 3 * DAY));
        let view = fold(&l, cleared, 0, EPOCH + 4 * DAY, None);
        assert_eq!(view.entries["c"].parent, None);
    }

    #[test]
    fn parent_tag_are_inert_while_hidden_and_frozen_after_restore() {
        // §2.1/B4: an event landing while archived (or wrong) is kept in history and
        // changes nothing; a later restore re-exposes the hide-time set, not the
        // inert events. Both hidden states reachable from long-term are exercised.
        for hide in [Kind::Archive, Kind::Wrong] {
            let l = ledger(vec![
                entry("x", &(EPOCH - 30 * DAY).to_string()),
                entry("p", &(EPOCH - 30 * DAY).to_string()),
                entry("q", &(EPOCH - 30 * DAY).to_string()),
            ]);
            let events = vec![
                on("o", EPOCH),
                tag_ev("t1", "x", "area", Some("deploy"), EPOCH + DAY),
                parent_ev("p1", "x", Some("p"), EPOCH + DAY),
                ev("h", hide, Some("x"), EPOCH + 2 * DAY),
                tag_ev("t2", "x", "area", Some("hidden"), EPOCH + 3 * DAY),
                tag_ev("t3", "x", "new", Some("v"), EPOCH + 3 * DAY),
                parent_ev("p2", "x", Some("q"), EPOCH + 3 * DAY),
            ];
            let hidden_view = fold(&l, events.clone(), 0, EPOCH + 3 * DAY + DAY / 2, None);
            let s = &hidden_view.entries["x"];
            assert!(s.state.is_hidden());
            assert_eq!(s.parent.as_deref(), Some("p"), "{hide:?}");
            assert_eq!(
                s.tags,
                BTreeMap::from([("area".to_string(), "deploy".to_string())]),
                "{hide:?}"
            );
            let mut restored = events;
            restored.push(ev("r", Kind::Restore, Some("x"), EPOCH + 4 * DAY));
            let view = fold(&l, restored, 0, EPOCH + 5 * DAY, None);
            let s = &view.entries["x"];
            assert_eq!(s.state, State::LongTerm, "{hide:?}");
            assert_eq!(
                s.parent.as_deref(),
                Some("p"),
                "{hide:?} frozen set restored"
            );
            assert_eq!(
                s.tags,
                BTreeMap::from([("area".to_string(), "deploy".to_string())]),
                "{hide:?}"
            );
            assert_eq!(s.history.len(), 7, "{hide:?} inert events stay in history");
        }
    }

    #[test]
    fn racing_parent_events_the_later_cycle_is_refused() {
        let l = ledger(vec![
            entry("a", &(EPOCH - 30 * DAY).to_string()),
            entry("b", &(EPOCH - 30 * DAY).to_string()),
        ]);
        let events = vec![
            on("o", EPOCH),
            parent_ev("p1", "a", Some("b"), EPOCH + DAY),
            parent_ev("p2", "b", Some("a"), EPOCH + 2 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        assert_eq!(view.entries["a"].parent.as_deref(), Some("b"));
        assert_eq!(
            view.entries["b"].parent, None,
            "the cycle-closing event is skipped"
        );
        assert_eq!(view.entries["b"].history.len(), 1, "but kept in history");
    }

    #[test]
    fn racing_parent_cycle_through_a_superseded_successor_is_refused() {
        // a6: A->B1 stands; B1 is superseded by B2; B2->A written against B2's chain
        // closes A->B1->B2->A through the successor walk, so the fold pass skips it.
        // A's declared parent stays B1 verbatim (§2.2) while its effective parent is B2.
        let mut b2 = entry("b2", &(EPOCH + DAY).to_string());
        b2.supersedes = Some("b1".to_string());
        let l = ledger(vec![
            entry("a", &(EPOCH + DAY).to_string()),
            entry("b1", &EPOCH.to_string()),
            b2,
        ]);
        let events = vec![
            on("o", EPOCH),
            parent_ev("p1", "a", Some("b1"), EPOCH + DAY),
            parent_ev("p2", "b2", Some("a"), EPOCH + 2 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        assert_eq!(view.entries["a"].parent.as_deref(), Some("b1"));
        assert_eq!(view.entries["b2"].parent, None);
        assert_eq!(effective_parent(&view, &l, "a"), Some("b2".to_string()));
    }

    #[test]
    fn parent_depth_sixteen_ancestors_ok_seventeen_refused() {
        let mut entries: Vec<MemoryEntry> = (0..=17)
            .map(|i| entry(&format!("n{i}"), &(EPOCH + DAY).to_string()))
            .collect();
        entries[0].recorded_at = EPOCH.to_string();
        let l = ledger(entries);
        let mut events = vec![on("o", EPOCH)];
        for i in 1..=17 {
            events.push(parent_ev(
                &format!("p{i}"),
                &format!("n{i}"),
                Some(&format!("n{}", i - 1)),
                EPOCH + i as i128 * DAY,
            ));
        }
        let view = fold(&l, events, 0, EPOCH + 30 * DAY, None);
        assert_eq!(view.entries["n16"].parent.as_deref(), Some("n15"));
        assert_eq!(
            view.entries["n17"].parent, None,
            "a 17th ancestor is refused"
        );
        assert_eq!(effective_parent(&view, &l, "n16"), Some("n15".to_string()));
    }

    #[test]
    fn effective_parent_reparents_past_hidden_and_superseded() {
        // a11: archive the parent and the child re-parents to the grandparent;
        // restore it and the child points at it again — no event writes any of this.
        let l = ledger(vec![
            entry("g", &(EPOCH - 30 * DAY).to_string()),
            entry("p", &(EPOCH - 30 * DAY).to_string()),
            entry("c", &(EPOCH - 30 * DAY).to_string()),
        ]);
        let base = vec![
            on("o", EPOCH),
            parent_ev("p1", "p", Some("g"), EPOCH + DAY),
            parent_ev("p2", "c", Some("p"), EPOCH + DAY),
        ];
        let view = fold(&l, base.clone(), 0, EPOCH + 2 * DAY, None);
        assert_eq!(effective_parent(&view, &l, "c"), Some("p".to_string()));
        let mut archived = base.clone();
        archived.push(ev("a", Kind::Archive, Some("p"), EPOCH + 2 * DAY));
        let view = fold(&l, archived.clone(), 0, EPOCH + 3 * DAY, None);
        assert_eq!(effective_parent(&view, &l, "c"), Some("g".to_string()));
        archived.push(ev("r", Kind::Restore, Some("p"), EPOCH + 3 * DAY));
        let view = fold(&l, archived, 0, EPOCH + 4 * DAY, None);
        assert_eq!(effective_parent(&view, &l, "c"), Some("p".to_string()));

        // a12: a declared parent superseded twice follows the full chain.
        let mut p2 = entry("p2", &(EPOCH + DAY).to_string());
        p2.supersedes = Some("p1".to_string());
        let mut p3 = entry("p3", &(EPOCH + 2 * DAY).to_string());
        p3.supersedes = Some("p2".to_string());
        let l = ledger(vec![
            entry("p1", &EPOCH.to_string()),
            p2,
            p3,
            entry("c", &(EPOCH + DAY).to_string()),
        ]);
        let events = vec![
            on("o", EPOCH),
            parent_ev("p9", "c", Some("p1"), EPOCH + DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        assert_eq!(
            view.entries["c"].parent.as_deref(),
            Some("p1"),
            "stored verbatim"
        );
        assert_eq!(effective_parent(&view, &l, "c"), Some("p3".to_string()));
    }

    #[test]
    fn effective_parent_missing_self_and_beyond_cap_are_none() {
        let l = ledger(vec![
            entry("c", &(EPOCH - 30 * DAY).to_string()),
            entry("s", &(EPOCH - 30 * DAY).to_string()),
        ]);
        let events = vec![
            on("o", EPOCH),
            parent_ev("p1", "c", Some("missing-id"), EPOCH + DAY),
            parent_ev("p2", "s", Some("s"), EPOCH + DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 2 * DAY, None);
        assert_eq!(
            view.entries["c"].parent.as_deref(),
            Some("missing-id"),
            "stored verbatim"
        );
        assert_eq!(effective_parent(&view, &l, "c"), None);
        assert_eq!(
            view.entries["s"].parent, None,
            "a self-parent closes a cycle at once"
        );
        assert_eq!(effective_parent(&view, &l, "s"), None);

        // The read walk itself stops at 16 ancestors (§2.2's one wording), even on a
        // hand-built view whose chain the fold pass would never have admitted: a visible
        // root 17 steps up is beyond the cap and not claimed.
        let mut chain: Vec<MemoryEntry> = (0..=17)
            .map(|i| entry(&format!("m{i}"), &(EPOCH + DAY).to_string()))
            .collect();
        chain[0].recorded_at = EPOCH.to_string();
        let l = ledger(chain);
        let mut entries = HashMap::new();
        for i in 0..=17 {
            let is_root = i == 0;
            entries.insert(
                format!("m{i}"),
                EntryState {
                    state: if is_root {
                        State::LongTerm
                    } else {
                        State::Archived
                    },
                    due_at_ns: None,
                    history: Vec::new(),
                    parent: if is_root {
                        None
                    } else {
                        Some(format!("m{}", i - 1))
                    },
                    tags: BTreeMap::new(),
                },
            );
        }
        let view = LifecycleView {
            enabled: true,
            epoch_ns: Some(EPOCH),
            entries,
            superseded: Vec::new(),
            orphans: Vec::new(),
            unreadable: 0,
        };
        // m16's walk meets the visible root m0 as its 16th ancestor: claimed.
        assert_eq!(effective_parent(&view, &l, "m16"), Some("m0".to_string()));
        // m17's root would be the 17th ancestor: not claimed.
        assert_eq!(effective_parent(&view, &l, "m17"), None);
    }

    #[test]
    fn walk_stops_at_missing_parent_names_only_a_missing_declared_parent() {
        // 2b §4.3's resend trigger, fold level: the walk from `c` stops at `missing` (in a
        // subset ledger that lacks it) — a disagreement to resend wide over. A visible
        // parent, a parentless entry, and a disabled view are not disagreements.
        let l = ledger(vec![
            entry("c", &(EPOCH - 30 * DAY).to_string()),
            entry("visible", &(EPOCH - 30 * DAY).to_string()),
            entry("nested", &(EPOCH - 30 * DAY).to_string()),
        ]);
        let events = vec![
            on("o", EPOCH),
            parent_ev("p1", "c", Some("missing"), EPOCH + DAY),
            parent_ev("p2", "nested", Some("visible"), EPOCH + DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 2 * DAY, None);
        assert!(walk_stops_at_missing_parent(&view, &l, "c"));
        assert!(!walk_stops_at_missing_parent(&view, &l, "nested"));
        assert!(!walk_stops_at_missing_parent(&view, &l, "visible"));
        let off = fold(&l, vec![], 0, EPOCH + 2 * DAY, None);
        assert!(
            !walk_stops_at_missing_parent(&off, &l, "c"),
            "no states, no claim"
        );
    }

    #[test]
    fn active_successor_walks_supersession_to_the_active_entry() {
        let mut b = entry("b", &(EPOCH + DAY).to_string());
        b.supersedes = Some("a".to_string());
        let mut c = entry("c", &(EPOCH + 2 * DAY).to_string());
        c.supersedes = Some("b".to_string());
        let l = ledger(vec![entry("a", &EPOCH.to_string()), b, c]);
        assert_eq!(active_successor(&l, "a"), Some("c".to_string()));
        assert_eq!(active_successor(&l, "b"), Some("c".to_string()));
        assert_eq!(active_successor(&l, "c"), Some("c".to_string()));
        assert_eq!(active_successor(&l, "nobody"), None);
    }

    #[test]
    fn parent_event_on_a_superseded_child_stays_superseded() {
        let mut new = entry("new", &(EPOCH + DAY).to_string());
        new.supersedes = Some("old".to_string());
        let l = ledger(vec![entry("old", &EPOCH.to_string()), new]);
        let events = vec![
            on("o", EPOCH),
            parent_ev("p1", "old", Some("new"), EPOCH + 2 * DAY),
        ];
        let view = fold(&l, events, 0, EPOCH + 3 * DAY, None);
        assert_eq!(view.entries["new"].parent, None);
        assert_eq!(view.superseded.len(), 1);
        assert_eq!(view.superseded[0].0, "old");
        assert_eq!(view.superseded[0].1[0].id, "p1");
    }

    #[test]
    fn stamp_lands_after_existing_later_event() {
        let events = vec![
            ev("a", Kind::Archive, Some("x"), 500),
            ev("b", Kind::Archive, Some("y"), 900),
            on("c", 700),
        ];
        assert_eq!(stamp(100, &events, Some("x")), 501);
        assert_eq!(stamp(1000, &events, Some("x")), 1000);
        assert_eq!(stamp(100, &events, Some("z")), 100);
        assert_eq!(stamp(100, &events, None), 701);
    }
}
