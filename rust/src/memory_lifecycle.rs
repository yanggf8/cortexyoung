//! Pure fold of the shared lifecycle table over the ledger (issue #11, phase 1a).
//!
//! Nothing here touches storage or reads a clock: events and the ledger go in, a `LifecycleView` comes
//! out. Style follows `remind.rs`: an unknown kind from a newer build decodes and changes nothing.

use crate::memory::{active_entries, MemoryLedger};
use crate::memory_tiers::parse_recorded_ns;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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
        Kind::Unknown => "unknown",
    }
}

const KNOWN_KINDS: [&str; 7] = [
    "on", "off", "promote", "archive", "drop", "restore", "wrong",
];

/// Kinds removed on 2026-12-30 (#50). Their rows stay in the shared table, and an older cort may
/// still write them: a ledger reads exactly as if they were not there, whatever else they hold.
const RETIRED_KINDS: [&str; 2] = ["parent", "tag"];

enum Row {
    Event(Box<LifecycleEvent>),
    Unreadable,
    /// A retired kind, or a newer build's row we cannot even place: it changes nothing and is
    /// not counted.
    Ignored,
}

/// A row of a removed kind ([`RETIRED_KINDS`]).
pub(crate) fn is_retired(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body).is_ok_and(|value| {
        value
            .get("kind")
            .and_then(|kind| kind.as_str())
            .is_some_and(|kind| RETIRED_KINDS.contains(&kind))
    })
}

fn classify(body: &str) -> Row {
    if is_retired(body) {
        return Row::Ignored;
    }
    let value = serde_json::from_str::<serde_json::Value>(body).ok();
    let kind = value
        .as_ref()
        .and_then(|v| v.get("kind"))
        .and_then(|k| k.as_str());
    let future_kind = kind.is_some_and(|k| !KNOWN_KINDS.contains(&k));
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
                }))
            }
            _ => Row::Ignored,
        };
    }
    match serde_json::from_str::<LifecycleEvent>(body) {
        Ok(event) if time_of(&event).is_some() && has_required_entry(&event) => {
            Row::Event(Box::new(event))
        }
        _ => Row::Unreadable,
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
        State::Active => &[Kind::Archive, Kind::Drop, Kind::Wrong],
        State::Archived | State::Dropped => &[Kind::Restore, Kind::Wrong],
        State::Wrong => &[Kind::Restore],
    }
}

/// What the stored events say about an entry. Where a visible entry stands in the summary and in
/// searches is `memory_stage`'s, from the use trail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Active,
    Archived,
    Dropped,
    Wrong,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Archived => "archived",
            Self::Dropped => "dropped",
            Self::Wrong => "wrong",
        }
    }

    /// The hidden state a hit's `lifecycle` label names.
    pub fn parse_hidden(s: &str) -> Option<State> {
        [Self::Archived, Self::Dropped, Self::Wrong]
            .into_iter()
            .find(|state| state.as_str() == s)
    }

    pub fn is_hidden(self) -> bool {
        self != Self::Active
    }
}

#[derive(Clone, Debug)]
pub struct EntryState {
    pub state: State,
    /// The latest `restore` that was applied.
    pub restored_ns: Option<i128>,
    pub history: Vec<LifecycleEvent>,
}

#[derive(Clone, Debug)]
pub struct LifecycleView {
    pub enabled: bool,
    pub entries: HashMap<String, EntryState>,
    pub unreadable: usize,
}

impl LifecycleView {
    /// `None` when the project is not enabled.
    pub fn state_of(&self, id: &str) -> Option<State> {
        if !self.enabled {
            return None;
        }
        self.entries.get(id).map(|e| e.state)
    }
}

/// The event that put a hidden entry where it is: replay the history, taking only events of the
/// kind the state names, skipping those that arrive while hidden and letting a `restore` of a
/// hidden entry reopen it.
pub fn release_of(state: State, history: &[LifecycleEvent]) -> Option<&LifecycleEvent> {
    let kind = match state {
        State::Archived => Kind::Archive,
        State::Dropped => Kind::Drop,
        State::Wrong => Kind::Wrong,
        State::Active => return None,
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

/// Follow `supersedes`/`resolves` from `id` to the entry that is active now (a -> b -> c names
/// c): itself when `id` is already active in the ledger, `None` when `id` is absent from the
/// ledger being read or the chain dead-ends. The one successor walk:
/// `lifecycle_store`'s write verbs use it to name what superseded an id.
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

/// Fold `events` over the active entries of `ledger`.
pub fn fold(
    ledger: &MemoryLedger,
    events: Vec<LifecycleEvent>,
    unreadable: usize,
) -> LifecycleView {
    let mut ordered: Vec<(i128, LifecycleEvent)> = events
        .into_iter()
        .filter_map(|e| time_of(&e).map(|t| (t, e)))
        .collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));

    let mut enabled = false;
    let mut per_entry: HashMap<String, Vec<(i128, LifecycleEvent)>> = HashMap::new();
    for (at, event) in ordered {
        match (event.kind, event.entry.clone()) {
            (Kind::On, _) => enabled = true,
            (Kind::Off, _) => enabled = false,
            (_, Some(id)) => per_entry.entry(id).or_default().push((at, event)),
            (_, None) => {}
        }
    }

    let mut entries = HashMap::new();
    if enabled {
        for entry in active_entries(ledger) {
            let mut run = EntryState {
                state: State::Active,
                restored_ns: None,
                history: Vec::new(),
            };
            // A stored `promote` once made an entry long-term, where a `drop` was not allowed;
            // such a `drop` stays ignored, so the entry stays visible.
            let mut promoted = false;
            for (at, event) in per_entry.remove(&entry.id).unwrap_or_default() {
                promoted |= event.kind == Kind::Promote && run.state == State::Active;
                if allowed(run.state).contains(&event.kind)
                    && !(promoted && event.kind == Kind::Drop)
                {
                    match event.kind {
                        Kind::Drop => run.state = State::Dropped,
                        Kind::Archive => run.state = State::Archived,
                        Kind::Wrong => run.state = State::Wrong,
                        Kind::Restore => {
                            run.state = State::Active;
                            run.restored_ns = Some(at);
                        }
                        _ => {}
                    }
                }
                run.history.push(event);
            }
            entries.insert(entry.id.clone(), run);
        }
    }
    LifecycleView {
        enabled,
        entries,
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
    use crate::memory::MemoryEntry;

    #[test]
    fn parse_hidden_names_the_hidden_states_only() {
        for s in [State::Archived, State::Dropped, State::Wrong] {
            assert_eq!(State::parse_hidden(s.as_str()), Some(s));
        }
        assert_eq!(State::parse_hidden("active"), None);
        assert_eq!(State::parse_hidden("rare"), None);
    }

    const DAY: i128 = crate::memory_tiers::DAY_NS;
    const EPOCH: i128 = 1_000_000 * 1_000_000_000;

    fn entry(id: &str) -> MemoryEntry {
        serde_json::from_value(serde_json::json!({
            "id": id, "key": format!("key-{id}"), "claim": "claim",
            "source": format!(".cort-unsourced/{id}"), "source_line": 1,
            "source_sha256": "", "unsourced": true, "recorded_at": EPOCH.to_string(),
        }))
        .unwrap()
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
        }
    }

    fn on(id: &str, at: i128) -> LifecycleEvent {
        ev(id, Kind::On, None, at)
    }

    fn state(view: &LifecycleView, id: &str) -> State {
        view.entries[id].state
    }

    fn folded(events: Vec<LifecycleEvent>) -> LifecycleView {
        fold(&ledger(vec![entry("x")]), events, 0)
    }

    #[test]
    fn a_drop_after_a_promote_stays_ignored() {
        let promote = || ev("p1", Kind::Promote, Some("x"), EPOCH + DAY);
        let dropped = |id: &str, at| ev(id, Kind::Drop, Some("x"), at);
        let view = folded(vec![
            on("o1", EPOCH),
            promote(),
            dropped("d1", EPOCH + 2 * DAY),
        ]);
        assert_eq!(state(&view, "x"), State::Active);
        // The promotion outlasts an archive and its restore.
        let view = folded(vec![
            on("o1", EPOCH),
            promote(),
            ev("a1", Kind::Archive, Some("x"), EPOCH + 2 * DAY),
            ev("r1", Kind::Restore, Some("x"), EPOCH + 3 * DAY),
            dropped("d1", EPOCH + 4 * DAY),
        ]);
        assert_eq!(state(&view, "x"), State::Active);
        // Without a promote a drop hides, and restore brings it back; a promote while hidden
        // was never applied, so a later drop still counts.
        let view = folded(vec![on("o1", EPOCH), dropped("d1", EPOCH + DAY)]);
        assert_eq!(state(&view, "x"), State::Dropped);
        let view = folded(vec![
            on("o1", EPOCH),
            dropped("d1", EPOCH + DAY),
            ev("p2", Kind::Promote, Some("x"), EPOCH + 2 * DAY),
            ev("r1", Kind::Restore, Some("x"), EPOCH + 3 * DAY),
        ]);
        assert_eq!(state(&view, "x"), State::Active);
        let view = folded(vec![
            on("o1", EPOCH),
            dropped("d1", EPOCH + DAY),
            ev("p2", Kind::Promote, Some("x"), EPOCH + 2 * DAY),
            ev("r1", Kind::Restore, Some("x"), EPOCH + 3 * DAY),
            dropped("d2", EPOCH + 4 * DAY),
        ]);
        assert_eq!(state(&view, "x"), State::Dropped);
    }

    #[test]
    fn no_switch_is_disabled() {
        let view = folded(vec![]);
        assert!(!view.enabled);
        assert_eq!(view.state_of("x"), None);
        assert!(view.entries.is_empty());
    }

    #[test]
    fn off_after_on_disables() {
        let view = folded(vec![
            on("o1", EPOCH),
            ev("o2", Kind::Off, None, EPOCH + DAY),
        ]);
        assert!(!view.enabled);
        assert_eq!(view.state_of("x"), None);
        assert!(view.entries.is_empty());
    }

    #[test]
    fn earlier_run_events_still_apply() {
        let view = folded(vec![
            on("o1", EPOCH),
            ev("a1", Kind::Archive, Some("x"), EPOCH + DAY),
            ev("o2", Kind::Off, None, EPOCH + 2 * DAY),
            on("o3", EPOCH + 3 * DAY),
        ]);
        assert!(view.enabled);
        assert_eq!(state(&view, "x"), State::Archived);
    }

    #[test]
    fn stored_promote_events_change_nothing_by_themselves() {
        let view = folded(vec![
            on("o", EPOCH),
            ev("p", Kind::Promote, Some("x"), EPOCH + DAY),
        ]);
        assert_eq!(state(&view, "x"), State::Active);
        assert_eq!(view.entries["x"].restored_ns, None);
        assert_eq!(view.entries["x"].history.len(), 1);
    }

    #[test]
    fn restore_reopens_and_records_when_and_is_inert_on_a_visible_entry() {
        let view = folded(vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("x"), EPOCH + DAY),
            ev("r", Kind::Restore, Some("x"), EPOCH + 2 * DAY),
        ]);
        assert_eq!(state(&view, "x"), State::Active);
        assert_eq!(view.entries["x"].restored_ns, Some(EPOCH + 2 * DAY));
        let view = folded(vec![
            on("o", EPOCH),
            ev("r", Kind::Restore, Some("x"), EPOCH + 2 * DAY),
        ]);
        assert_eq!(view.entries["x"].restored_ns, None);
    }

    #[test]
    fn equal_recorded_at_ordered_by_id() {
        let t = EPOCH + DAY;
        let view = folded(vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("x"), t),
            ev("b", Kind::Restore, Some("x"), t),
        ]);
        assert_eq!(state(&view, "x"), State::Active);
        let view = folded(vec![
            on("o", EPOCH),
            ev("b", Kind::Archive, Some("x"), t),
            ev("a", Kind::Restore, Some("x"), t),
        ]);
        assert_eq!(state(&view, "x"), State::Archived);
    }

    #[test]
    fn unknown_kind_changes_nothing() {
        let view = folded(vec![
            on("o", EPOCH),
            ev("u", Kind::Unknown, Some("x"), EPOCH + DAY),
        ]);
        assert_eq!(state(&view, "x"), State::Active);
        assert_eq!(view.entries["x"].history.len(), 1);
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
        let view = fold(&ledger(vec![]), events, unreadable);
        assert_eq!(view.unreadable, 3);
        assert!(view.enabled);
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
        assert_eq!(
            allowed(State::Active),
            [Kind::Archive, Kind::Drop, Kind::Wrong]
        );
        assert_eq!(allowed(State::Archived), [Kind::Restore, Kind::Wrong]);
        assert_eq!(allowed(State::Dropped), [Kind::Restore, Kind::Wrong]);
        assert_eq!(allowed(State::Wrong), [Kind::Restore]);
    }

    #[test]
    fn wrong_hides_from_any_state_and_restore_resumes_the_trail() {
        let events = vec![
            on("o", EPOCH),
            ev("w", Kind::Wrong, Some("x"), EPOCH + 2 * DAY),
            ev("a", Kind::Archive, Some("x"), EPOCH + 3 * DAY),
        ];
        let view = folded(events.clone());
        assert_eq!(state(&view, "x"), State::Wrong);
        assert_eq!(view.entries["x"].history.len(), 2);
        let mut restored = events;
        restored.push(ev("r", Kind::Restore, Some("x"), EPOCH + 5 * DAY));
        let view = folded(restored);
        assert_eq!(state(&view, "x"), State::Active);
        assert_eq!(view.entries["x"].history.len(), 3);
        let view = folded(vec![
            on("o", EPOCH),
            ev("a", Kind::Archive, Some("x"), EPOCH + DAY),
            ev("w", Kind::Wrong, Some("x"), EPOCH + 2 * DAY),
        ]);
        assert_eq!(state(&view, "x"), State::Wrong);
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
        // Numeric order: archive@999 then restore@1000 (string order would reverse them).
        let view = folded(vec![
            on("o", 1),
            ev("r", Kind::Restore, Some("x"), 1000),
            ev("a", Kind::Archive, Some("x"), 999),
        ]);
        let s = &view.entries["x"];
        assert_eq!(s.state, State::Active);
        let order: Vec<&str> = s.history.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(order, ["a", "r"]);
        let view = folded(vec![
            on("o", 1),
            ev("z", Kind::Restore, Some("x"), 5),
            ev("m", Kind::Archive, Some("x"), 5),
        ]);
        assert_eq!(state(&view, "x"), State::Active);
    }

    #[test]
    fn retired_parent_and_tag_rows_read_as_absent() {
        // #50: whatever such a row holds, it is neither an event nor an unreadable row.
        let bodies: Vec<String> = [
            r#"{"id":"p1","kind":"parent","entry":"x","parent":"y","recorded_at":"100"}"#,
            r#"{"id":"p2","kind":"parent","entry":"x","parent":5,"recorded_at":"101"}"#,
            r#"{"id":"t1","kind":"tag","entry":"x","tag":"area","value":"v","recorded_at":"102"}"#,
            r#"{"kind":"tag"}"#,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(decode_rows(&bodies), (Vec::new(), 0));
    }

    #[test]
    fn active_successor_walks_supersession_to_the_active_entry() {
        let mut b = entry("b");
        b.supersedes = Some("a".to_string());
        let mut c = entry("c");
        c.supersedes = Some("b".to_string());
        let l = ledger(vec![entry("a"), b, c]);
        assert_eq!(active_successor(&l, "a"), Some("c".to_string()));
        assert_eq!(active_successor(&l, "b"), Some("c".to_string()));
        assert_eq!(active_successor(&l, "c"), Some("c".to_string()));
        assert_eq!(active_successor(&l, "nobody"), None);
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
