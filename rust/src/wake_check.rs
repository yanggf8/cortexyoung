//! Pure core of `cort wake check`: event model, fold and write bounds.
//! Nothing here touches the network or the disk.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const MAX_PROBE: usize = 600;
const MAX_EXPECT: usize = 300;
const MAX_IF_MISSING: usize = 300;
const MAX_SEAT: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventKind {
    Add,
    Remove,
    /// A kind written by a newer cort. The fold keeps it in its check's history (or the
    /// orphans) and lets it change nothing: not the active add, the fields, nor the last
    /// activity.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeCheckEvent {
    pub id: String,
    pub kind: EventKind,
    /// The check's name, on an add and on a remove alike (the name is the check's identity;
    /// the event id only identifies the row).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_missing: Option<String>,
    /// Only on rows an older cort wrote: roles are retired and no add carries one now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The seat the check is for, `<host>/<tmux session>` as [`crate::handoff::Place`] spells
    /// it; absent means every session of the project. An older cort ignores the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    pub recorded_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// The kind as it is spelled in a stored body.
pub fn kind_name(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Add => "add",
        EventKind::Remove => "remove",
        EventKind::Unknown => "unknown",
    }
}

/// One stored event body. A row of a kind this version does not know is read leniently, so a
/// newer cort's fields cannot break an older one: whatever strings it carries (`check`,
/// machine stamps, harness) are kept, and its other fields read as absent. A body that is
/// not JSON, or a known kind whose fields do not parse, is still an error.
pub fn parse_event(body: &str) -> Result<WakeCheckEvent, String> {
    let error = match serde_json::from_str::<WakeCheckEvent>(body) {
        Ok(event) => return Ok(event),
        Err(error) => error.to_string(),
    };
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| error.clone())?;
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
    match value.get("kind").and_then(|v| v.as_str()) {
        Some("add" | "remove") | None => return Err(error),
        Some(_) => {}
    }
    let id = text("id").ok_or_else(|| error.clone())?;
    Ok(WakeCheckEvent {
        id,
        kind: EventKind::Unknown,
        check: text("check"),
        probe: None,
        expect: None,
        if_missing: None,
        role: None,
        seat: None,
        recorded_at: text("recorded_at").unwrap_or_else(|| "0".to_string()),
        recorded_machine: text("recorded_machine"),
        recorded_machine_source: text("recorded_machine_source"),
        harness: text("harness"),
    })
}

/// One active check as the fold leaves it: the newest add since the last remove, with that
/// add's fields.
#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub name: String,
    pub probe: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub if_missing: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    pub add: WakeCheckEvent,
    pub events: Vec<WakeCheckEvent>,
    pub last_activity: String,
}

/// Which sessions a check is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target<'a> {
    Anywhere,
    Seat(&'a str),
    /// An old row filed for a role and never bound since: it runs nowhere.
    RetiredRole(&'a str),
}

impl Check {
    pub fn target(&self) -> Target<'_> {
        match (&self.seat, &self.role) {
            (Some(seat), _) => Target::Seat(seat),
            (None, Some(role)) => Target::RetiredRole(role),
            (None, None) => Target::Anywhere,
        }
    }

    /// Whether a session at `seat` (`None` outside tmux) runs this check: a bound one only at
    /// exactly its own seat.
    pub fn applies_to(&self, seat: Option<&str>) -> bool {
        match self.target() {
            Target::Anywhere => true,
            Target::Seat(own) => seat == Some(own),
            Target::RetiredRole(_) => false,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Folded {
    /// Name order: probes run sequentially in name order, so the fold emits them that way.
    pub checks: Vec<Check>,
    pub orphan_events: Vec<WakeCheckEvent>,
}

fn ns(event: &WakeCheckEvent) -> i128 {
    event.recorded_at.parse().unwrap_or(0)
}

fn order(a: &WakeCheckEvent, b: &WakeCheckEvent) -> std::cmp::Ordering {
    ns(a).cmp(&ns(b)).then_with(|| a.id.cmp(&b.id))
}

/// Fold every event of a project into its active checks: the latest add per name wins, a
/// remove deletes the check, and a later add brings it back. Events of a name no add ever
/// carried -- and events with no name at all -- are `orphan_events`, never dropped. No
/// `now`: a check's state never changes with time, so the fold needs none.
pub fn fold(events: Vec<WakeCheckEvent>) -> Folded {
    let mut sorted = events;
    sorted.sort_by(order);
    let mut by_name: HashMap<String, Vec<WakeCheckEvent>> = HashMap::new();
    let mut orphan_events = Vec::new();
    for event in sorted {
        match event.check.clone() {
            Some(name) => by_name.entry(name).or_default().push(event),
            None => orphan_events.push(event),
        }
    }
    let mut checks = Vec::new();
    for (name, events) in by_name {
        // A name no add ever carried is not a check: every event it holds is an orphan. A
        // remove of a name some add carried is ordinary history, never an orphan.
        if !events.iter().any(|e| e.kind == EventKind::Add) {
            orphan_events.extend(events);
            continue;
        }
        // The newest add after the last remove is the one the state rests on; everything
        // before it is history.
        let Some(add) = events
            .iter()
            .rev()
            .take_while(|e| e.kind != EventKind::Remove)
            .find(|e| e.kind == EventKind::Add)
            .cloned()
        else {
            // The last event for this name is a remove: the check is deleted, and its
            // events stay readable through the stored rows alone.
            continue;
        };
        let last_activity = events
            .iter()
            .filter(|e| e.kind != EventKind::Unknown)
            .map(ns)
            .chain([ns(&add)])
            .max()
            .unwrap_or(0);
        checks.push(Check {
            name,
            probe: add.probe.clone().unwrap_or_default(),
            expect: add.expect.clone(),
            if_missing: add.if_missing.clone(),
            role: add.role.clone(),
            seat: add.seat.clone(),
            add,
            events,
            last_activity: last_activity.to_string(),
        });
    }
    checks.sort_by(|a, b| a.name.cmp(&b.name));
    orphan_events.sort_by(order);
    Folded {
        checks,
        orphan_events,
    }
}

/// A check name: `[a-z0-9][a-z0-9-]{0,39}`.
pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    match bytes.first() {
        Some(b) if b.is_ascii_lowercase() || b.is_ascii_digit() => {}
        _ => return false,
    }
    bytes.len() <= 40
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn check(what: &str, value: &str, max: usize) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err(format!("wake_check_control_chars: {what}"));
    }
    if value.chars().count() > max {
        return Err(format!(
            "wake_check_too_long: {what} exceeds {max} characters"
        ));
    }
    Ok(())
}

/// The seat a new or re-filed check is for: `--anywhere` (`None`), `--seat`, else this
/// session's own. `here` asks tmux, so it runs only when neither flag answered.
pub fn target_seat(
    seat: Option<String>,
    anywhere: bool,
    here: impl FnOnce() -> Option<String>,
) -> Result<Option<String>, String> {
    if anywhere {
        return Ok(None);
    }
    seat.or_else(here).map(Some).ok_or_else(|| {
        "wake_check_no_seat: no tmux session answered here, so there is no seat to bind to; pass \
         --seat <host>/<tmux session>, or --anywhere for every session of the project; nothing \
         was written"
            .to_string()
    })
}

fn validate_seat(seat: &str) -> Result<(), String> {
    check("seat", seat, MAX_SEAT)?;
    let shaped = seat
        .split_once('/')
        .is_some_and(|(host, session)| !host.is_empty() && !session.is_empty());
    // tmux never lets a session name hold a colon: `s:w` names a window, and a seat with one
    // would match no session, silently.
    if !shaped || seat.contains(':') {
        return Err(format!(
            "wake_check_seat_invalid: {seat:?} must be <host>/<tmux session>, without a window"
        ));
    }
    Ok(())
}

/// The part of an add's bounds a `bind` gives itself: the check's name and the seat.
pub fn validate_target(name: &str, seat: Option<&str>) -> Result<(), String> {
    if !valid_name(name) {
        return Err(format!(
            "wake_check_name_invalid: {name:?} must match [a-z0-9][a-z0-9-]{{0,39}}"
        ));
    }
    seat.map_or(Ok(()), validate_seat)
}

/// Bounds for `add`: the name's shape, a nonempty probe, the `--expect` regex compiling
/// (it is validated here so a stored check can never carry a pattern the runner cannot
/// read), the seat's shape, control characters refused, lengths capped.
pub fn validate_add(
    name: &str,
    probe: &str,
    expect: Option<&str>,
    if_missing: Option<&str>,
    seat: Option<&str>,
) -> Result<(), String> {
    validate_target(name, seat)?;
    if probe.trim().is_empty() {
        return Err("wake_check_probe_empty: --probe needs a command".to_string());
    }
    check("probe", probe, MAX_PROBE)?;
    if let Some(expect) = expect {
        check("expect", expect, MAX_EXPECT)?;
        regex::Regex::new(expect).map_err(|error| {
            format!("wake_check_expect_invalid: {expect:?} is not a valid regex: {error}")
        })?;
    }
    if let Some(if_missing) = if_missing {
        check("if_missing", if_missing, MAX_IF_MISSING)?;
    }
    Ok(())
}
