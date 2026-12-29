//! Pure core of `cort snap`, `cort sleep` and `cort handoff`: the handoff event model, the
//! fold that decides which items are open, and the write bounds. Nothing here touches the
//! network or the disk; the one machine fact it reads is the time zone, through
//! [`crate::remind::local_midnight`], the same FFI every other date in cort uses.

use crate::question;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Item text bound, bytes.
pub const MAX_ITEM_TEXT: usize = 300;
/// Items per one snap or sleep.
pub const MAX_ITEMS: usize = 20;
/// Items the sleep `hook-sleep` writes by itself may carry: a full snap, a full note and the
/// session's open background work. Wider than [`MAX_ITEMS`], which bounds what a person or an
/// agent types, because what is cut here is lost (#41 A).
pub const MAX_HANDOVER_ITEMS: usize = 60;
/// The role every new snap/sleep/seed event carries (#41): the
/// event's `role` field is never omitted, because an older cort's `check_event` refuses a
/// snap/sleep/seed without one and the whole project's handoff read then fails. The
/// parenthesis can never collide with a real role name (the name is `[a-z0-9-]`), and an
/// older cort's fold keeps skipping these items' role filter.
pub const NO_ROLE: &str = "(none)";
/// A handoff item the brief lists is recorded within this window (#41 D): older open items
/// are one count line pointing at `cort handoff list`.
pub const BRIEF_ITEMS_MAX_AGE_NS: i128 = 7 * 24 * 60 * 60 * 1_000_000_000;
/// How many adoption items a new session's brief lists; the rest is a count line (#41).
pub const MAX_BRIEF_ITEMS: usize = 8;
/// How many un-slept sessions of each kind (ended here, not closed elsewhere) a brief details.
pub const MAX_SESSION_LINES: usize = 3;
/// `--why` bound, bytes.
pub const MAX_WHY: usize = 200;
/// `--probe` bound, bytes: a probe is one shell command, stored only (the wake tickets run it).
pub const MAX_PROBE: usize = 300;
/// `--until` bound, bytes: a date (`YYYY-MM-DD`) or short free text.
pub const MAX_UNTIL: usize = 100;
/// The final words a sleep can put on an item. `done` and `abandoned` close it;
/// `handed_over` and `unhandled` leave it open for the next session.
pub const SLEEP_STATUSES: [&str; 4] = ["done", "handed_over", "abandoned", "unhandled"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventKind {
    Snap,
    Sleep,
    Adopt,
    Drop,
    Seed,
    /// A kind written by a newer cort. It is kept (in [`Handoffs::unknown_events`]) and changes
    /// nothing: not the sessions, the snaps, nor any item's state.
    #[serde(other)]
    Unknown,
}

/// The kind as it is spelled in a stored body.
pub fn kind_name(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Snap => "snap",
        EventKind::Sleep => "sleep",
        EventKind::Adopt => "adopt",
        EventKind::Drop => "drop",
        EventKind::Seed => "seed",
        EventKind::Unknown => "unknown",
    }
}

/// One item of a snap or a sleep. `status` is a sleep's final word on the item; on a snap it is
/// absent (the write bounds refuse one, and the fold ignores any a hand-written row carries).
/// `origin` names where a sleep's item came from (`note` or `seed`, #41 D): set on the items a
/// sleep takes from the note or the seed, absent on snap items and on every manual `--item`, so
/// only an `origin` item is superseded by the same session's newer sleep. An old row without it
/// is never superseded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffItem {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// One item of a `seed` event, in the db form (`snap_seed::Seed::to_db`): `kind`, `id`, `text`
/// and `fire_at_ns` only -- never a path, which stays in the local seed file (§3.1, §13.6). The
/// `seed` event's body carries these under `items`; on [`HandoffEvent`] they live in
/// `seed_items` (never serialized under that name -- `handoff_store` writes them as `items`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedDbItem {
    pub kind: crate::snap_seed::ItemKind,
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fire_at_ns: Option<i64>,
}

impl From<&crate::snap_seed::SeedItem> for SeedDbItem {
    fn from(item: &crate::snap_seed::SeedItem) -> Self {
        SeedDbItem {
            kind: item.kind,
            id: item.id.clone(),
            text: item.text.clone(),
            fire_at_ns: item.fire_at_ns,
        }
    }
}

impl From<&SeedDbItem> for crate::snap_seed::SeedItem {
    fn from(item: &SeedDbItem) -> Self {
        crate::snap_seed::SeedItem {
            kind: item.kind,
            id: item.id.clone(),
            text: item.text.clone(),
            fire_at_ns: item.fire_at_ns,
            output_path: None,
            zoneout_output_bytes: None,
            zoneout_output_mtime_ns: None,
        }
    }
}

/// One stored event body. `snap`/`sleep` carry `role`, `session`, `host` and `items`;
/// `adopt`/`drop` carry the `item` id they act on (`adopt` also the adopting `session`, `drop`
/// its `--why`). A row of a kind this version does not know is read leniently, so a newer
/// cort's fields cannot break an older one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffEvent {
    pub id: String,
    pub kind: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<HandoffItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// A `seed` event's items in the db form. Serialized by `handoff_store` under `items` (see
    /// [`SeedDbItem`]); this field itself is skipped so the stored body has exactly one `items`.
    #[serde(default, skip_serializing)]
    pub seed_items: Option<Vec<SeedDbItem>>,
    /// A `seed` event's note (#21 §2.2), beside `items` in the stored body: no paths and no
    /// capture fields ever ride in it. Absent on every other kind, and in every body an older
    /// cort wrote. Never read by the typed parse (`skip_deserializing`): only `parse_event`'s
    /// seed re-read fills it, so a `note` key of any shape on any other kind can never fail
    /// the typed parse of that event.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub note: Option<crate::snap_seed::Note>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub recorded_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Where the event was written: `<host>/<tmux session>` (#41). Absent when the writer
    /// was not in tmux. A "same place" reader (same seat AND same pane) may treat an
    /// un-slept writer as ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    /// The tmux pane the event was written in (`%` + digits, `$TMUX_PANE`, #41 B).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    /// How an automatic sleep was built (#41): [`HANDOVER_FULL`] when `hook-sleep` had read the
    /// database, so its items are the session's whole handover; [`HANDOVER_LOCAL`] when a later
    /// `hook-wake` rebuilt it from an ended marker and the seed file alone. Absent on a manual
    /// old row; [`HANDOVER_MANUAL`] on a `cort sleep`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover: Option<String>,
    /// On a [`HANDOVER_LOCAL`] sleep: the note was explicitly cleared, so the database's copy
    /// must not come back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_cleared: Option<bool>,
    /// On a [`HANDOVER_LOCAL`] sleep: it ends only the session's note here, because the session
    /// ended in another project and handed its background work over there (#44). The background
    /// work this project's seed still names is not handed over a second time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_only: Option<bool>,
}

/// A known kind carries the fields its fold needs. A row without them is an error like any
/// known kind whose fields do not parse: letting it through would fold it under an empty
/// session or role and silently lose the items.
fn check_event(event: &HandoffEvent) -> Result<(), String> {
    let nonempty = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    let missing = |field: &str| {
        Err(format!(
            "handoff_missing_field: {} {} needs {field}",
            kind_name(event.kind),
            event.id
        ))
    };
    match event.kind {
        EventKind::Snap | EventKind::Sleep | EventKind::Seed => {
            if !nonempty(&event.role) {
                return missing("role");
            }
            if !nonempty(&event.session) {
                return missing("session");
            }
            Ok(())
        }
        EventKind::Adopt => {
            if !nonempty(&event.session) {
                return missing("session");
            }
            if !nonempty(&event.item) {
                return missing("item");
            }
            Ok(())
        }
        EventKind::Drop => {
            if !nonempty(&event.item) {
                return missing("item");
            }
            Ok(())
        }
        EventKind::Unknown => Ok(()),
    }
}

/// One stored event body. A body that is not JSON, or a known kind whose fields do not parse,
/// is an error. A kind this version does not know is read leniently (the reminder rule):
/// well-shaped fields parse as themselves, and only a body the typed parse cannot take falls
/// back to its strings (items dropped). Either way the fold lets an unknown kind change
/// nothing, so a newer cort cannot break an older one.
pub fn parse_event(body: &str) -> Result<HandoffEvent, String> {
    let error = match serde_json::from_str::<HandoffEvent>(body) {
        Ok(mut event) => {
            check_event(&event)?;
            if event.kind == EventKind::Seed {
                // The typed parse read the db-form `items` as snap items (only `text` survives
                // that); re-read them as seed items and drop the snap reading. Items that do
                // not parse as seed items make the whole event `Unknown` -- the fold then
                // ignores it (it neither replaces nor clears the current seed), instead of
                // reading it as an empty seed.
                let seed_items = serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .and_then(|value| value.get("items").cloned())
                    .and_then(|items| serde_json::from_value(items).ok());
                match seed_items {
                    Some(items) => event.seed_items = Some(items),
                    None => event.kind = EventKind::Unknown,
                }
                // The note degrades the same way (#21 §2.2): present but undecodable makes the
                // whole event `Unknown`, never a crash and never an empty seed. Absent (an
                // older cort's body) is `None`. The typed parse never reads `note`; this re-read is the
                // only decoder.
                let note = serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .and_then(|value| value.get("note").cloned());
                match note {
                    None | Some(serde_json::Value::Null) => event.note = None,
                    Some(raw) => match serde_json::from_value::<crate::snap_seed::Note>(raw) {
                        Ok(note) => event.note = Some(note),
                        Err(_) => event.kind = EventKind::Unknown,
                    },
                }
                event.items = None;
            }
            return Ok(event);
        }
        Err(error) => error.to_string(),
    };
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| error.clone())?;
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
    match value.get("kind").and_then(|v| v.as_str()) {
        // A `seed` whose items do not parse falls through to the `Unknown` reading below, so
        // the fold ignores it rather than failing the whole read or clearing the seed.
        Some("seed") => {}
        Some("snap" | "sleep" | "adopt" | "drop") | None => return Err(error),
        Some(_) => {}
    }
    let id = text("id").ok_or_else(|| error.clone())?;
    Ok(HandoffEvent {
        id,
        kind: EventKind::Unknown,
        role: text("role"),
        session: text("session"),
        host: text("host"),
        items: None,
        item: text("item"),
        seed_items: None,
        note: None,
        why: text("why"),
        recorded_at: text("recorded_at").unwrap_or_else(|| "0".to_string()),
        recorded_machine: text("recorded_machine"),
        recorded_machine_source: text("recorded_machine_source"),
        harness: text("harness"),
        seat: text("seat"),
        pane: text("pane"),
        handover: None,
        note_cleared: None,
        note_only: None,
    })
}

/// Where a session writes from (#41): the seat (`<host>/<tmux session>`, `None` outside
/// tmux) and the tmux pane (`$TMUX_PANE` as `%` + digits). Carried on every snap/sleep/seed
/// event a hook or a manual verb writes, so a later brief can tell "same place" (same seat
/// AND same pane, both present) from "not closed" -- and adopt an un-slept same-place
/// session's snap items as a crash. The detection is injectable: [`Place::detect`] takes
/// the env and the tmux lookup as inputs, so no test depends on the machine's tmux.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Place {
    pub seat: Option<String>,
    pub pane: Option<String>,
}

impl Place {
    /// Detect this process's place from the pieces [`handoff_store::detect_place`] passes
    /// in: `$TMUX_PANE` (validated as `%` + digits) and the tmux lookup's
    /// `session:window` answer (the same bounded `tmux display-message` call
    /// `board_identity` resolves with, never run on this pure core's own). No tmux, an
    /// error or a timeout means no seat; a pane that is not `%` + digits is no pane.
    pub fn detect(
        tmux_pane: impl FnOnce() -> Option<String>,
        tmux_target: impl FnOnce() -> Option<String>,
        host: impl FnOnce() -> String,
    ) -> Place {
        let pane = tmux_pane().filter(|pane| valid_pane(pane));
        let seat = tmux_target()
            .and_then(|target| target.split(':').next().map(str::to_string))
            .filter(|session| !session.is_empty())
            .map(|session| format!("{}/{}", host(), session));
        Place { seat, pane }
    }

    /// Same seat AND same pane, both present: the one reader an un-slept writer is
    /// "ended" for (#41 B).
    pub fn same_place(&self, seat: Option<&str>, pane: Option<&str>) -> bool {
        self.seat.is_some()
            && self.pane.is_some()
            && seat == self.seat.as_deref()
            && pane == self.pane.as_deref()
    }
}

/// A tmux pane id's shape: `%` followed by one or more digits.
pub fn valid_pane(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() > 1 && bytes[0] == b'%' && bytes[1..].iter().all(u8::is_ascii_digit)
}

/// The marker a non-headless `hook-sleep` writes before any network call (#41 A), under
/// `ended/<sha256(session)>.json` in the memory data directory, so a session's end can
/// never lose its handover to a failed read, a failed or unknown write, a timeout or a
/// watchdog exit: the next non-headless `hook-wake` on that machine for the same project
/// re-sends the sleep as `INSERT OR IGNORE` with this event id, built from this marker plus
/// the seed file. `ended_at_ns` is the sleep's `recorded_at`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndedMarker {
    pub session: String,
    pub project: String,
    /// The role the sleep carries (`(none)` since roles were switched off).
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    /// The sleep event's `recorded_at`, as ns since the epoch.
    pub ended_at_ns: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// The sleep event's id: the re-send uses exactly this id, so an unknown write that did
    /// land is not duplicated.
    pub event_id: String,
    /// The finished sleep, once `hook-sleep` had read the database and built it: a re-send
    /// replays it as it is. Absent when the hook got no further than the read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<HandoffEvent>,
    /// `event` was built while the session's local seed file was there but did not read, so it
    /// may lack that file's note: once it is stored, the file is still to be handed over.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seed_unread: bool,
    /// The sha256 of each form of the local seed file that `event` accounts for: the bytes the
    /// hook read, and what it leaves there when the write fails. A re-send removes only one of
    /// these, so a note written after the end is kept. Absent in a marker an older cort
    /// wrote, whose re-send leaves the file alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_versions: Option<Vec<String>>,
    /// `event` is only the session's note (or its clear), for the project the note was written
    /// for while the session ended in another one (#44). Such a marker lies beside the session's
    /// own, one per project, and never touches the seed file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub note_only: bool,
    /// The note (or its clear) the hook read first, with its project, until `event` is there
    /// (#47): the seed file may hold another by the time a re-send reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_note: Option<crate::snap_seed::Seed>,
}

/// `HandoffItem::origin` of a text taken from the session's note.
pub const ORIGIN_NOTE: &str = "note";
/// `HandoffItem::origin` of an item taken from the session's seed.
pub const ORIGIN_SEED: &str = "seed";

/// `HandoffEvent::handover`: built with the database read.
pub const HANDOVER_FULL: &str = "full";
/// `HandoffEvent::handover`: rebuilt from local files alone.
pub const HANDOVER_LOCAL: &str = "local";
/// `HandoffEvent::handover`: typed by a person or an agent with `cort sleep`. It says nothing
/// about the note or the background work, so it ends neither.
pub const HANDOVER_MANUAL: &str = "manual";

/// Whether an item is settled for its own session's next sleep: dropped, or adopted by
/// another session. A session that took its own item back after a resume still has it to do.
pub fn closed_for_handover(item: &FoldedItem) -> bool {
    match item.state {
        ItemState::Dropped => true,
        ItemState::Adopted => item.adopted_by.as_deref() != Some(item.session.as_str()),
        _ => false,
    }
}

/// An item id in its event's own order: `x:2` before `x:10`.
fn id_order(id: &str) -> (&str, usize) {
    match id.rsplit_once(':') {
        Some((event, index)) => (event, index.parse().unwrap_or(usize::MAX)),
        None => (id, 0),
    }
}

/// An item's id: the event that wrote it, and its index there.
pub fn item_id(event_id: &str, index: usize) -> String {
    format!("{event_id}:{index}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemState {
    /// Waiting for the next session: from a sleep with `handed_over`/`unhandled`, or from the
    /// last snap of a session that never slept (crash).
    Open,
    Adopted,
    Dropped,
    /// Its `--until` date (as `YYYY-MM-DD`) has ended in this machine's local zone.
    Expired,
    /// A sleep's `done`.
    Done,
    /// A sleep's `abandoned`.
    Abandoned,
    /// The same session ended again and a newer sleep superseded this `origin` item (#41
    /// D): still in the fold, no longer open, never adoptable. An item without `origin`
    /// never lands here.
    Superseded,
}

impl ItemState {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemState::Open => "open",
            ItemState::Adopted => "adopted",
            ItemState::Dropped => "dropped",
            ItemState::Expired => "expired",
            ItemState::Done => "done",
            ItemState::Abandoned => "abandoned",
            ItemState::Superseded => "superseded",
        }
    }
}

/// A later adopt of the same item by another session: first wins, and the loser is reported
/// here rather than silently forgotten.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AdoptConflict {
    pub session: String,
    pub event: String,
}

/// One item as the fold sees it. `id` is `<event id>:<n>` of the event that wrote it -- also
/// when a zero-item snap carried it forward, so an adopt keeps addressing the same item.
#[derive(Clone, Debug, Serialize)]
pub struct FoldedItem {
    pub id: String,
    pub role: String,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// The sleep's status word when the item came from a sleep (`handed_over`, `unhandled`,
    /// `done`, `abandoned`); absent on a crash item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The item's own `--why`, or the drop's `--why` when a drop closed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub recorded_at: String,
    pub state: ItemState,
    /// The item came from a sleep (its status word is that sleep's), not from a snap that
    /// was never followed by one (the crash reading).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub from_sleep: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adopted_by: Option<String>,
    /// The session a drop named, when it named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_by: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub adopt_conflicts: Vec<AdoptConflict>,
    /// The writing event's seat (#41): sorts a same-seat reader's items first in the brief's
    /// adoption list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    /// Where the item came from when a sleep took it from the note or the seed (#41 D);
    /// absent on snap items, manual `--item`s and every old row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// One item of a snap as the wake brief shows it: the working set, not a claim about state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SnapItem {
    pub id: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
}

/// A session's last snap and its effective items: its own when it wrote any, else the previous
/// snap's carried forward (`carried_from` names the snap that wrote those items). Only snaps
/// after the session's last sleep count.
#[derive(Clone, Debug, Serialize)]
pub struct SessionSnap {
    pub event: String,
    pub role: String,
    pub recorded_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub carried_from: Option<String>,
    pub items: Vec<SnapItem>,
}

/// A session's current seed as the fold sees it: its newest `seed` event (which replaces its
/// earlier ones; a seed with neither items nor a note clears them, as does its sleep).
/// Read-only in-flight lines for the role's holder -- never adoptable, never a snap item
/// (§3.1); t4 reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionSeed {
    pub event: String,
    pub role: String,
    pub recorded_at: String,
    pub items: Vec<SeedDbItem>,
    /// The newest seed event's note (#21 §2.2), when it carried one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<crate::snap_seed::Note>,
}

/// What the fold knows about one session.
#[derive(Clone, Debug, Serialize)]
pub struct SessionState {
    pub session: String,
    /// The role of the session's last snap or sleep.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_snap: Option<SessionSnap>,
    /// The session's last event is a sleep: it is gone (until a resume writes again), and its
    /// sleeps' items are its handover. `last_snap` is then `None`: a snap before a sleep
    /// belongs to an earlier epoch.
    pub slept: bool,
    /// The session wrote at least one snap (in any epoch).
    pub snapped: bool,
    /// The session's current seed (newest `seed` event, cleared by a seed with neither items
    /// nor a note, or by a sleep).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<SessionSeed>,
    /// The newest `recorded_at` among the session's events.
    pub last_activity: String,
    /// The host of its newest event that names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The place of the session's newest event (#41), whatever kind it was: `None` when that
    /// event was written outside tmux, and on every old row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Handoffs {
    /// Every item the fold holds, open and closed, in `(recorded_at, id)` order.
    pub items: Vec<FoldedItem>,
    pub sessions: Vec<SessionState>,
    /// Adopt/drop events that changed nothing: an id the fold never held, or an item already
    /// closed. Kept, never dropped.
    pub orphan_events: Vec<HandoffEvent>,
    /// Events of a kind this version does not know. They change nothing.
    pub unknown_events: Vec<HandoffEvent>,
}

/// What a session continuing on the same role picks up: its own last snap.
#[derive(Clone, Debug, Serialize)]
pub struct SnapBrief {
    pub event: String,
    pub role: String,
    pub recorded_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub carried_from: Option<String>,
    pub items: Vec<SnapItem>,
}

/// An un-slept session this brief reads as **same place** (#41 B: same seat AND same pane,
/// both present): it probably ended without closing, so its snap items are adoptable crash
/// items and its note and seed show read-only. Its seed is display-only, exactly as before:
/// never adoptable, never an id.
#[derive(Clone, Debug, Serialize)]
pub struct EndedSession {
    pub session: String,
    /// The session's newest `recorded_at` -- "when it last wrote".
    pub last_wrote: String,
    /// Its last snap's still-open items, adoptable (the crash reading).
    pub items: Vec<FoldedItem>,
    /// Its current seed's note, when the seed carries one.
    pub note: Option<crate::snap_seed::Note>,
    /// Its current seed's items, read-only beside the note.
    pub seed_items: Vec<SeedDbItem>,
}

impl EndedSession {
    /// The note's lines, then the seed's: what a brief shows without ids.
    pub fn read_only_texts(&self) -> Vec<String> {
        let mut texts = self
            .note
            .as_ref()
            .map(|note| note.texts())
            .unwrap_or_default();
        texts.extend(self.seed_items.iter().map(|item| item.text.clone()));
        texts
    }
}

/// An un-slept session somewhere else, read-only (#41 C): one line naming where it is and
/// when it last wrote, and one text of what it is on. To take its work over a reader adopts
/// explicitly -- its snap items are never offered as adoptable.
#[derive(Clone, Debug, Serialize)]
pub struct NotClosed {
    pub session: String,
    pub seat: Option<String>,
    pub host: Option<String>,
    pub last_wrote: String,
    /// The `next` text, else `doing`, else the first open item's text.
    pub text: Option<String>,
}

/// What a new session can take over (#41): the project's open sleep items, whatever their
/// role, plus the un-slept sessions the brief reports. Replaces the role-based adoption.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ProjectAdoption {
    /// Open items the project's sleeps left open, whatever their role: this seat's first,
    /// then newest first.
    pub items: Vec<FoldedItem>,
    /// Open sleep items recorded before the brief's 7-day window: a count, not lines.
    pub older: usize,
    /// Un-slept sessions this brief reads as same place, newest last wrote first.
    pub ended: Vec<EndedSession>,
    /// Other un-slept sessions (activity within the window), same seat first then newest
    /// first.
    pub not_closed: Vec<NotClosed>,
}

impl ProjectAdoption {
    /// Whether the brief has nothing to say in the handoff section.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
            && self.older == 0
            && self.ended.is_empty()
            && self.not_closed.is_empty()
    }

    /// The adoptable items the brief lists with ids, in display order: the capped sleep
    /// items, then each same-place session's snap items. The probe specs and the section's
    /// rendering share this order.
    pub fn shown_items(&self) -> Vec<&FoldedItem> {
        let mut out: Vec<&FoldedItem> = self.items.iter().take(MAX_BRIEF_ITEMS).collect();
        for ended in self.ended.iter().take(MAX_SESSION_LINES) {
            out.extend(ended.items.iter());
        }
        out
    }
}

/// Whether an un-slept session has anything a brief reports: a still-open snap item, or a
/// current seed (items or a note; the fold never keeps a `Some` empty seed).
fn unslept_has_handover(state: &SessionState, handoffs: &Handoffs) -> bool {
    let open_snap = state.last_snap.as_ref().is_some_and(|snap| {
        snap.items.iter().any(|item| {
            handoffs
                .items
                .iter()
                .any(|folded| folded.id == item.id && folded.state == ItemState::Open)
        })
    });
    open_snap || state.seed.is_some()
}

/// The new session's adoption view (#41): every open item the project's sleeps left open,
/// whatever their role (a resumed session gets back what it handed over; a session's own
/// un-slept snap items are never adoption items -- they show only through the seat rules
/// below), capped at [`MAX_BRIEF_ITEMS`] with older open items as one count; and the
/// un-slept sessions, read-only unless this brief reads as same place. Liveness is never
/// inferred from leases here (#41 §6): an un-slept session is either same place (its snap
/// items adoptable, its note and seed read-only) or `not closed` (one line).
pub fn project_adoption(
    handoffs: &Handoffs,
    current_session: &str,
    place: &Place,
    now_ns: i128,
) -> ProjectAdoption {
    let mut items: Vec<FoldedItem> = Vec::new();
    let mut older = 0usize;
    for item in &handoffs.items {
        if item.state != ItemState::Open || !item.from_sleep {
            continue;
        }
        if now_ns.saturating_sub(ns(&item.recorded_at)) > BRIEF_ITEMS_MAX_AGE_NS {
            older += 1;
            continue;
        }
        items.push(item.clone());
    }
    // This seat's items first, then newest first.
    let same_seat = |item: &FoldedItem| {
        place
            .seat
            .as_deref()
            .is_some_and(|seat| item.seat.as_deref() == Some(seat))
    };
    items.sort_by(|a, b| {
        same_seat(b)
            .cmp(&same_seat(a))
            .then_with(|| ns(&b.recorded_at).cmp(&ns(&a.recorded_at)))
            .then_with(|| id_order(&a.id).cmp(&id_order(&b.id)))
    });

    let mut ended: Vec<EndedSession> = Vec::new();
    let mut not_closed: Vec<NotClosed> = Vec::new();
    // Un-slept sessions, activity within the window, never this one. Same place first,
    // then same seat, then newest.
    let mut unslept: Vec<&SessionState> = handoffs
        .sessions
        .iter()
        // A sleep clears the seed, so a seed beside `slept` is work written after a resume.
        .filter(|s| s.session != current_session && (!s.slept || s.seed.is_some()))
        .filter(|s| now_ns.saturating_sub(ns(&s.last_activity)) <= BRIEF_ITEMS_MAX_AGE_NS)
        .filter(|s| unslept_has_handover(s, handoffs))
        .collect();
    let same_place = |s: &SessionState| place.same_place(s.seat.as_deref(), s.pane.as_deref());
    let session_seat_here = |s: &SessionState| {
        place
            .seat
            .as_deref()
            .is_some_and(|seat| s.seat.as_deref() == Some(seat))
    };
    unslept.sort_by(|a, b| {
        same_place(b)
            .cmp(&same_place(a))
            .then_with(|| session_seat_here(b).cmp(&session_seat_here(a)))
            .then_with(|| ns(&b.last_activity).cmp(&ns(&a.last_activity)))
            .then_with(|| b.session.cmp(&a.session))
    });
    for state in unslept {
        let open_snap_items: Vec<FoldedItem> = handoffs
            .items
            .iter()
            .filter(|item| {
                item.session == state.session && !item.from_sleep && item.state == ItemState::Open
            })
            .cloned()
            .collect();
        if same_place(state) {
            ended.push(EndedSession {
                session: state.session.clone(),
                last_wrote: state.last_activity.clone(),
                items: open_snap_items,
                note: state.seed.as_ref().and_then(|seed| seed.note.clone()),
                seed_items: state
                    .seed
                    .as_ref()
                    .map(|seed| seed.items.clone())
                    .unwrap_or_default(),
            });
        } else {
            let note = state.seed.as_ref().and_then(|seed| seed.note.as_ref());
            let first_item = open_snap_items
                .first()
                .map(|item| item.text.clone())
                .or_else(|| {
                    state
                        .seed
                        .as_ref()
                        .and_then(|seed| seed.items.first())
                        .map(|item| item.text.clone())
                });
            let text = note
                .and_then(|note| note.next.clone())
                .or_else(|| note.and_then(|note| note.doing.clone()))
                .or(first_item);
            not_closed.push(NotClosed {
                session: state.session.clone(),
                seat: state.seat.clone(),
                host: state.host.clone(),
                last_wrote: state.last_activity.clone(),
                text,
            });
        }
    }
    ProjectAdoption {
        items,
        older,
        ended,
        not_closed,
    }
}

fn ns(raw: &str) -> i128 {
    raw.parse().unwrap_or(0)
}

fn order(a: &HandoffEvent, b: &HandoffEvent) -> std::cmp::Ordering {
    ns(&a.recorded_at)
        .cmp(&ns(&b.recorded_at))
        .then_with(|| a.id.cmp(&b.id))
}

/// A sleep's word on an item: `done` and `abandoned` close it; `handed_over`, `unhandled`, a
/// missing status, or a word a newer cort wrote leave it open (the safe reading -- nothing is
/// lost by assuming nobody finished it).
fn status_state(status: Option<&str>) -> ItemState {
    match status {
        Some("done") => ItemState::Done,
        Some("abandoned") => ItemState::Abandoned,
        _ => ItemState::Open,
    }
}

/// One item a snap holds: where it was written (a zero-item snap carries the previous snap's
/// items forward under their original ids) and what it says.
struct SourceItem {
    event: String,
    at: String,
    index: usize,
    item: HandoffItem,
}

/// The effective snap of a session's current epoch: its last snap since the last sleep, with
/// the items that snap means (its own, or the previous snap's carried forward).
struct EffectiveSnap {
    event: HandoffEvent,
    items: Vec<SourceItem>,
    carried_from: Option<String>,
}

/// The snap `snap` makes effective after `previous` (the same epoch's effective snap): its own
/// items when it wrote any, else the previous snap's carried forward. `carried_from` names the
/// snap that *wrote* the carried items, so it resolves as an item id's event even through a
/// chain of zero-item snaps.
fn next_effective(previous: Option<EffectiveSnap>, snap: &HandoffEvent) -> EffectiveSnap {
    let own: Vec<SourceItem> = snap
        .items
        .iter()
        .flatten()
        .enumerate()
        .map(|(index, item)| SourceItem {
            event: snap.id.clone(),
            at: snap.recorded_at.clone(),
            index,
            item: item.clone(),
        })
        .collect();
    if !own.is_empty() {
        return EffectiveSnap {
            event: snap.clone(),
            items: own,
            carried_from: None,
        };
    }
    let items = previous.map(|p| p.items).unwrap_or_default();
    EffectiveSnap {
        event: snap.clone(),
        carried_from: items.first().map(|source| source.event.clone()),
        items,
    }
}

/// Fold every handoff event of a project. A session's history is a sequence of *epochs*
/// separated by sleeps (a resumed Claude Code session reuses its id, so one session can sleep
/// and snap again): the effective snap is computed only from the snaps after the session's last
/// sleep, and every sleep's `handed_over` / `unhandled` items stay open until adopted, dropped
/// or expired whatever later snaps say. A session whose last event is a snap has not slept
/// (crash reading): that snap's items are open too. Adopt and drop close an item (first adopt
/// wins, a later one by another session is a conflict on the item); an open item whose `--until`
/// parses as `YYYY-MM-DD` and whose local day has ended is expired. Everything else -- earlier
/// snaps, a sleep's `done`/`abandoned` items, adopt/drop that changed nothing, unknown kinds --
/// changes no item and is kept where the answer can show it.
pub fn fold(events: Vec<HandoffEvent>, now_ns: i128) -> Handoffs {
    let mut seen = std::collections::HashSet::new();
    let mut events: Vec<_> = events
        .into_iter()
        .filter(|event| seen.insert(event.id.clone()))
        .collect();
    events.sort_by(order);

    // Per session, in arrival order: its snaps and sleeps, the last activity, and the last
    // known place (#41: the newest event carrying a seat or pane, whatever kind it was).
    struct SessionAcc {
        events: Vec<HandoffEvent>,
        last_activity: String,
        host: Option<String>,
        seat: Option<String>,
        pane: Option<String>,
    }
    let mut acc: HashMap<String, SessionAcc> = HashMap::new();
    let mut orphan_events = Vec::new();
    let mut unknown_events = Vec::new();
    for event in &events {
        match event.kind {
            EventKind::Unknown => unknown_events.push(event.clone()),
            EventKind::Snap | EventKind::Sleep | EventKind::Seed => {
                if let Some(session) = event.session.clone().filter(|s| !s.trim().is_empty()) {
                    let a = acc.entry(session).or_insert(SessionAcc {
                        events: Vec::new(),
                        last_activity: event.recorded_at.clone(),
                        host: None,
                        seat: None,
                        pane: None,
                    });
                    if ns(&event.recorded_at) > ns(&a.last_activity) {
                        a.last_activity = event.recorded_at.clone();
                    }
                    // The newest event's place, whole: a seat from one event and a pane from
                    // another would name a place the session never was in.
                    if event.host.is_some() {
                        a.host = event.host.clone();
                    }
                    a.seat = event.seat.clone();
                    a.pane = event.pane.clone();
                    a.events.push(event.clone());
                } else {
                    // A snap or sleep without a session cannot be placed; parse_event refuses
                    // these, so this holds a hand-written row.
                    orphan_events.push(event.clone());
                }
            }
            EventKind::Adopt | EventKind::Drop => {}
        }
    }

    // Candidates: the items that may be open, from each session's sleeps and final snap.
    struct Candidate {
        id: String,
        role: String,
        session: String,
        host: Option<String>,
        at: String,
        item: HandoffItem,
        from_sleep: bool,
        seat: Option<String>,
        /// The event that made it an item, which its id does not always name.
        producer: String,
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    // Per local-only sleep: the origins of the items the fold hands over beside it.
    let mut local_origins: HashMap<String, Vec<String>> = HashMap::new();
    // And the background texts among them.
    let mut local_seed_texts: HashMap<String, Vec<String>> = HashMap::new();
    let mut sessions: Vec<SessionState> = Vec::new();
    for (session, a) in &acc {
        let mut effective: Option<EffectiveSnap> = None;
        let mut slept = false;
        let mut snapped = false;
        let mut last_role: Option<String> = None;
        let mut current_seed: Option<SessionSeed> = None;
        for event in &a.events {
            if event.kind == EventKind::Seed {
                // The newest seed replaces the earlier ones; it clears them only when it has
                // neither items nor a note (#21 §2.2: a note alone keeps the current seed). A
                // seed changes no other state: it never sets `slept`/`snapped`, never ends a
                // session without sleep, and its items are never candidates (never adoptable).
                // A seed whose items did not parse (`seed_items` `None` -- `parse_event` makes
                // those `Unknown`, but a hand-built one can arrive here) is ignored like
                // `Unknown`: it neither replaces nor clears the current seed.
                if let Some(items) = &event.seed_items {
                    current_seed = if items.is_empty() && event.note.is_none() {
                        None
                    } else {
                        Some(SessionSeed {
                            event: event.id.clone(),
                            role: event.role.clone().unwrap_or_default(),
                            recorded_at: event.recorded_at.clone(),
                            items: items.clone(),
                            note: event.note.clone(),
                        })
                    };
                }
                continue;
            }
            last_role = event.role.clone();
            if event.kind == EventKind::Snap {
                slept = false;
                snapped = true;
                effective = Some(next_effective(effective.take(), event));
            } else {
                let own = event.items.as_deref().unwrap_or_default();
                let mut kept: Vec<String> = Vec::new();
                if event.handover.as_deref() == Some(HANDOVER_LOCAL) {
                    // Rebuilt without the database (#41 A): what only the database holds is
                    // handed over beside it. The snap items stay open under their own ids; the
                    // note and the background items become items of the seed event.
                    if let Some(snap) = effective.as_ref() {
                        for source in &snap.items {
                            let mut item = source.item.clone();
                            item.status = None;
                            kept.push(item.text.clone());
                            candidates.push(Candidate {
                                id: item_id(&source.event, source.index),
                                role: snap.event.role.clone().unwrap_or_default(),
                                session: session.clone(),
                                host: snap.event.host.clone(),
                                at: event.recorded_at.clone(),
                                item,
                                from_sleep: true,
                                seat: snap.event.seat.clone(),
                                producer: source.event.clone(),
                            });
                        }
                    }
                    if let Some(seed) = &current_seed {
                        let has_note = event.note_cleared == Some(true)
                            || own.iter().any(|i| i.origin.as_deref() == Some(ORIGIN_NOTE));
                        let note = seed
                            .note
                            .as_ref()
                            .map(|note| note.handover_texts())
                            .unwrap_or_default();
                        let texts = note
                            .into_iter()
                            .map(|text| (text, ORIGIN_NOTE))
                            .chain(seed.items.iter().map(|i| (i.text.clone(), ORIGIN_SEED)));
                        if !has_note && seed.note.is_some() {
                            // Recorded even when every text is already among the snap items.
                            local_origins
                                .entry(event.id.clone())
                                .or_default()
                                .push(ORIGIN_NOTE.to_string());
                        }
                        for (index, (text, origin)) in texts.enumerate() {
                            if (origin == ORIGIN_NOTE && has_note)
                                || (origin == ORIGIN_SEED && event.note_only == Some(true))
                                || kept.contains(&text)
                                || own.iter().any(|i| i.text == text)
                            {
                                continue;
                            }
                            if origin == ORIGIN_SEED {
                                local_seed_texts
                                    .entry(event.id.clone())
                                    .or_default()
                                    .push(text.clone());
                            }
                            kept.push(text.clone());
                            candidates.push(Candidate {
                                id: item_id(&seed.event, index),
                                role: seed.role.clone(),
                                session: session.clone(),
                                host: event.host.clone(),
                                at: event.recorded_at.clone(),
                                item: HandoffItem {
                                    text,
                                    probe: None,
                                    until: None,
                                    status: None,
                                    why: None,
                                    origin: Some(origin.to_string()),
                                },
                                from_sleep: true,
                                seat: event.seat.clone(),
                                producer: event.id.clone(),
                            });
                        }
                    }
                }
                slept = true;
                if event.handover.as_deref() != Some(HANDOVER_MANUAL) {
                    current_seed = None;
                }
                effective = None;
                // Every sleep's items count: the sleep is that epoch's final word.
                for (index, item) in own.iter().enumerate() {
                    // A snap item kept above keeps its probe and `until`, as in a full sleep.
                    if item.origin.is_some() && kept.contains(&item.text) {
                        continue;
                    }
                    candidates.push(Candidate {
                        id: item_id(&event.id, index),
                        role: event.role.clone().unwrap_or_default(),
                        session: session.clone(),
                        host: event.host.clone(),
                        at: event.recorded_at.clone(),
                        item: item.clone(),
                        from_sleep: true,
                        seat: event.seat.clone(),
                        producer: event.id.clone(),
                    });
                }
            }
        }
        if let Some(snap) = effective.as_ref() {
            // No sleep after the last snap: the crash reading, all items open. A snap item
            // never carries a status; a hand-written one is ignored.
            for source in &snap.items {
                let mut item = source.item.clone();
                item.status = None;
                candidates.push(Candidate {
                    id: item_id(&source.event, source.index),
                    role: snap.event.role.clone().unwrap_or_default(),
                    session: session.clone(),
                    host: snap.event.host.clone(),
                    at: source.at.clone(),
                    item,
                    from_sleep: false,
                    seat: snap.event.seat.clone(),
                    producer: source.event.clone(),
                });
            }
        }
        let snap_state = effective.as_ref().map(|snap| SessionSnap {
            event: snap.event.id.clone(),
            role: snap.event.role.clone().unwrap_or_default(),
            recorded_at: snap.event.recorded_at.clone(),
            carried_from: snap.carried_from.clone(),
            items: snap
                .items
                .iter()
                .map(|source| SnapItem {
                    id: item_id(&source.event, source.index),
                    text: source.item.text.clone(),
                    probe: source.item.probe.clone(),
                    until: source.item.until.clone(),
                })
                .collect(),
        });
        sessions.push(SessionState {
            session: session.clone(),
            role: last_role,
            last_snap: snap_state,
            slept,
            snapped,
            seed: current_seed,
            last_activity: a.last_activity.clone(),
            host: a.host.clone(),
            seat: a.seat.clone(),
            pane: a.pane.clone(),
        });
    }

    let producers: HashMap<String, String> = candidates
        .iter()
        .map(|c| (c.id.clone(), c.producer.clone()))
        .collect();
    let mut items: Vec<FoldedItem> = candidates
        .into_iter()
        .map(|c| {
            let state = if c.from_sleep {
                status_state(c.item.status.as_deref())
            } else {
                ItemState::Open
            };
            FoldedItem {
                id: c.id,
                role: c.role,
                session: c.session,
                host: c.host,
                text: c.item.text,
                probe: c.item.probe,
                until: c.item.until,
                status: c.item.status,
                why: c.item.why,
                recorded_at: c.at,
                state,
                from_sleep: c.from_sleep,
                adopted_by: None,
                dropped_by: None,
                adopt_conflicts: Vec::new(),
                seat: c.seat,
                origin: c.item.origin,
            }
        })
        .collect();
    let mut at: HashMap<String, usize> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        at.insert(item.id.clone(), index);
    }

    // Adopt and drop, in arrival order, on the items as they stand.
    for event in &events {
        let target = match event.kind {
            EventKind::Adopt | EventKind::Drop => event.item.clone(),
            _ => continue,
        };
        let Some(&index) = target.as_ref().and_then(|id| at.get(id)) else {
            orphan_events.push(event.clone());
            continue;
        };
        match event.kind {
            EventKind::Adopt => match items[index].state {
                ItemState::Open => {
                    items[index].state = ItemState::Adopted;
                    items[index].adopted_by = event.session.clone();
                }
                ItemState::Adopted => match event.session.as_deref() {
                    // The same session adopting again changes nothing.
                    session if items[index].adopted_by.as_deref() == session => {}
                    // A second adopt by another session: first wins, the loser is reported.
                    session => items[index].adopt_conflicts.push(AdoptConflict {
                        session: session.unwrap_or_default().to_string(),
                        event: event.id.clone(),
                    }),
                },
                _ => orphan_events.push(event.clone()),
            },
            _ => match items[index].state {
                ItemState::Open => {
                    items[index].state = ItemState::Dropped;
                    items[index].dropped_by = event.session.clone();
                    if event.why.is_some() {
                        items[index].why = event.why.clone();
                    }
                }
                _ => orphan_events.push(event.clone()),
            },
        }
    }

    // #41 D: a session's newer sleep supersedes its own older sleeps' still-open `origin`
    // items (the note and seed texts a re-end hands over again; without this every re-end
    // or re-sent sleep would pile up one more open copy of the same text). An item without
    // `origin` -- a snap item, a manual `cort sleep --item`, an old row -- is never
    // superseded, and an item already adopted or dropped keeps that state: only a
    // still-open `origin` item becomes `superseded`, never adoptable.
    //
    // Which sleeps say so: one `hook-sleep` built with the database read is the session's whole
    // handover and supersedes every origin. Any other sleep supersedes only an origin it
    // carries itself -- a manual `cort sleep` says nothing about the note.
    //
    // An older copy of the same text that another session adopted, or anyone dropped, also
    // closes a local-only sleep's copy: `hook-sleep` leaves such a text out when it can read.
    let closed_texts: Vec<(String, String, i128)> = items
        .iter()
        .filter(|item| closed_for_handover(item))
        .map(|item| {
            (
                item.session.clone(),
                item.text.clone(),
                ns(&item.recorded_at),
            )
        })
        .collect();
    let mut sleeps_of: HashMap<&str, Vec<&HandoffEvent>> = HashMap::new();
    for event in &events {
        if event.kind != EventKind::Sleep {
            continue;
        }
        let Some(session) = event.session.as_deref() else {
            continue;
        };
        sleeps_of.entry(session).or_default().push(event);
    }
    for item in &mut items {
        if item.state != ItemState::Open || !item.from_sleep || item.origin.is_none() {
            continue;
        }
        let Some(sleeps) = sleeps_of.get(item.session.as_str()) else {
            continue;
        };
        let producer = producers.get(&item.id).map_or("", String::as_str);
        let origin = item.origin.as_deref().unwrap_or_default();
        let at = ns(&item.recorded_at);
        let superseded = sleeps.iter().any(|sleep| {
            (ns(&sleep.recorded_at), sleep.id.as_str()) > (at, producer)
                && match sleep.handover.as_deref() {
                    Some(HANDOVER_FULL) => true,
                    // It knows the background work of one local file, not what an earlier end
                    // handed over: only its own copy of a text replaces an older one.
                    Some(HANDOVER_LOCAL) if origin == ORIGIN_SEED => {
                        sleep
                            .items
                            .iter()
                            .flatten()
                            .any(|own| own.text == item.text)
                            || local_seed_texts
                                .get(&sleep.id)
                                .is_some_and(|texts| texts.contains(&item.text))
                    }
                    _ => {
                        (origin == ORIGIN_NOTE && sleep.note_cleared == Some(true))
                            || sleep
                                .items
                                .iter()
                                .flatten()
                                .any(|own| own.origin == item.origin)
                            || local_origins
                                .get(&sleep.id)
                                .is_some_and(|origins| origins.iter().any(|o| o == origin))
                    }
                }
        });
        let from_resent = sleeps
            .iter()
            .any(|sleep| sleep.id == producer && sleep.handover.as_deref() == Some(HANDOVER_LOCAL));
        let closed_before = from_resent
            && closed_texts.iter().any(|(session, text, when)| {
                *session == item.session && *text == item.text && *when < at
            });
        if superseded || closed_before {
            item.state = ItemState::Superseded;
        }
    }

    // Expiry last: an item adopted or dropped before its day ended keeps that state.
    for item in &mut items {
        if item.state == ItemState::Open {
            if let Some(expiry) = item.until.as_deref().and_then(until_expiry_ns) {
                if now_ns >= expiry {
                    item.state = ItemState::Expired;
                }
            }
        }
    }

    items.sort_by(|a, b| {
        ns(&a.recorded_at)
            .cmp(&ns(&b.recorded_at))
            .then_with(|| id_order(&a.id).cmp(&id_order(&b.id)))
    });
    sessions.sort_by(|a, b| {
        ns(&a.last_activity)
            .cmp(&ns(&b.last_activity))
            .then_with(|| a.session.cmp(&b.session))
    });
    Handoffs {
        items,
        sessions,
        orphan_events,
        unknown_events,
    }
}

/// This session's last snap: what a `compact` or `resume` continues from. `None` when the
/// session never wrote one, or when its last event is a sleep (it is gone; a resume starts a
/// new epoch and takes its handover back through `wake`'s adoption view).
pub fn continuation(handoffs: &Handoffs, session: &str) -> Option<SnapBrief> {
    let state = handoffs.sessions.iter().find(|s| s.session == session)?;
    if state.slept {
        return None;
    }
    let snap = state.last_snap.as_ref()?;
    Some(SnapBrief {
        event: snap.event.clone(),
        role: snap.role.clone(),
        recorded_at: snap.recorded_at.clone(),
        carried_from: snap.carried_from.clone(),
        items: snap.items.clone(),
    })
}

/// This session's current seed: the newest `seed` event's items and note, unless a later seed
/// with neither cleared them or its sleep did. The holder's seed is read-only in-flight state
/// for t4 (§3.1); it is never an adoptable item.
pub fn current_seed(handoffs: &Handoffs, session: &str) -> Option<SessionSeed> {
    handoffs
        .sessions
        .iter()
        .find(|s| s.session == session)
        .and_then(|s| s.seed.clone())
}

fn days_in_month(y: i32, m: u32) -> Option<u32> {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => Some(29),
        2 => Some(28),
        _ => None,
    }
}

/// `YYYY-MM-DD` as a real calendar date, or `None` for anything else.
fn parse_date(raw: &str) -> Option<(i32, u32, u32)> {
    let b = raw.as_bytes();
    let two = |at: usize| match (b.get(at), b.get(at + 1)) {
        (Some(a), Some(c)) if a.is_ascii_digit() && c.is_ascii_digit() => {
            Some(u32::from((a - b'0') * 10 + (c - b'0')))
        }
        _ => None,
    };
    let (year, month, day) = match (b.len(), two(0), two(2), two(5), two(8), b.get(4), b.get(7)) {
        (10, Some(hi), Some(lo), Some(m), Some(d), Some(b'-'), Some(b'-')) => {
            ((hi * 100 + lo) as i32, m, d)
        }
        _ => return None,
    };
    let month_days = days_in_month(year, month)?;
    (day > 0 && day <= month_days).then_some((year, month, day))
}

/// The end of `until`'s local day -- the next local midnight, as ns since the epoch -- when
/// `until` is a `YYYY-MM-DD` date; free text (`"after the audit"`) never expires an item. The
/// day after is found on the calendar and its midnight asked of `mktime`, not computed as 24 h
/// on, so a day with a clock change ends at the right instant. The zone is the reading
/// machine's, read through the same `mktime` every other local date in cort uses; a zone it
/// cannot answer leaves the item open.
pub fn until_expiry_ns(until: &str) -> Option<i128> {
    let (y, m, d) = parse_date(until)?;
    let (y, m, d) = if days_in_month(y, m).is_some_and(|days| d < days) {
        (y, m, d + 1)
    } else if m < 12 {
        (y, m + 1, 1)
    } else {
        (y + 1, 1, 1)
    };
    crate::remind::local_midnight(y, m, d).ok()
}

/// Whether a `--until` value is meant as a date: four digits then a date separator
/// (`2026-12-20`, `2026/12/20`, `2026.12.20`, `2026-12-20T09:00`), or only digits and
/// separators with at least two of them (`12/20/2026`, `20-12-2026`). Such a value must be
/// exactly `YYYY-MM-DD`; anything else is free text.
fn looks_like_date(raw: &str) -> bool {
    let text = raw.trim();
    let sep = |c: char| matches!(c, '-' | '/' | '.');
    let b = text.as_bytes();
    let year_first = b.len() > 4 && b[..4].iter().all(u8::is_ascii_digit) && sep(b[4] as char);
    let only_date_chars = !text.is_empty()
        && text.chars().all(|c| c.is_ascii_digit() || sep(c))
        && text.chars().filter(|c| sep(*c)).count() >= 2;
    year_first || only_date_chars
}

/// The `--until` rule at write time, no clock: a value that looks like a date but is not
/// exactly a real `YYYY-MM-DD` (`2026/12/20`, a trailing space, `2026-02-30`) is refused rather
/// than stored as free text that would silently never expire.
pub fn validate_until_shape(item: usize, until: &str) -> Result<(), String> {
    if looks_like_date(until) && parse_date(until).is_none() {
        return Err(format!(
            "handoff_until_invalid: item {item} until {until:?} looks like a date but is not exactly YYYY-MM-DD"
        ));
    }
    Ok(())
}

/// A date `--until` that has already ended in this machine's local zone is refused
/// (`handoff_until_past`): the item would expire the moment it was written. Free text and a zone
/// `mktime` cannot answer pass; the shape is [`validate_until_shape`]'s.
pub fn validate_until_not_past(items: &[HandoffItem], now_ns: i128) -> Result<(), String> {
    for (index, item) in items.iter().enumerate() {
        if let Some(expiry) = item.until.as_deref().and_then(until_expiry_ns) {
            if now_ns >= expiry {
                return Err(format!(
                    "handoff_until_past: item {index} until {} has already ended",
                    item.until.as_deref().unwrap_or_default()
                ));
            }
        }
    }
    Ok(())
}

/// Resolve `<event id prefix>:<n>` to one item of the fold. The prefix is a unique lowercase
/// hex prefix (at least 8 characters) of the event that wrote the item, reusing question's
/// resolution and mapping its refusal words to handoff's.
/// The shape of an item id (`<event id prefix>:<n>`), checked with no fold: a last colon, a
/// lowercase hex prefix of at least 8 characters, a non-negative index. Ambiguity and
/// existence are the read's to answer; these refusals need no network.
pub fn check_item_id(raw: &str) -> Result<(), String> {
    let (prefix, index) = raw.rsplit_once(':').ok_or_else(|| {
        format!("handoff_id_invalid: {raw} needs <event id prefix>:<n> (like a1b2c3d4:0)")
    })?;
    if index.parse::<usize>().is_err() {
        return Err(format!(
            "handoff_id_invalid: {raw} needs <event id prefix>:<n> (like a1b2c3d4:0)"
        ));
    }
    // The same two refusals `resolve_prefix` gives, checked without a fold to resolve against.
    if prefix.len() < 8 {
        return Err("handoff_id_too_short".to_string());
    }
    if !prefix
        .chars()
        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    {
        return Err("handoff_not_found".to_string());
    }
    Ok(())
}

/// Resolve `<event id prefix>:<n>` to one item of the fold. The prefix is a unique lowercase
/// hex prefix (at least 8 characters) of the event that wrote the item, reusing question's
/// resolution and mapping its refusal words to handoff's.
pub fn resolve_item<'a>(handoffs: &'a Handoffs, raw: &str) -> Result<&'a FoldedItem, String> {
    let (prefix, index) = raw.rsplit_once(':').ok_or_else(|| {
        format!("handoff_id_invalid: {raw} needs <event id prefix>:<n> (like a1b2c3d4:0)")
    })?;
    let mut events: Vec<&str> = handoffs
        .items
        .iter()
        .map(|item| item.id.split(':').next().unwrap_or(""))
        .collect();
    events.sort_unstable();
    events.dedup();
    let event = question::resolve_prefix(events.into_iter(), prefix)
        .map_err(|e| e.replacen("question_", "handoff_", 1))?;
    let id = item_id(
        &event,
        index.parse::<usize>().map_err(|_| {
            format!("handoff_id_invalid: {raw} needs <event id prefix>:<n> (like a1b2c3d4:0)")
        })?,
    );
    handoffs
        .items
        .iter()
        .find(|item| item.id == id)
        .ok_or_else(|| format!("handoff_not_found: {raw}"))
}

fn check_text(what: &str, value: &str, max: usize, code: &str) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err(format!("handoff_control_chars: {what}"));
    }
    if value.len() > max {
        return Err(format!("{code}: {what} exceeds {max} bytes"));
    }
    Ok(())
}

/// Role and session bound, bytes.
pub const MAX_IDENTITY: usize = 128;

/// A role or session name: trimmed, never empty, at most [`MAX_IDENTITY`] bytes, no control
/// characters (a newline would split a lean row). Returns the trimmed value the write stores.
pub fn normalize_identity(flag: &str, value: &str) -> Result<String, String> {
    if value.chars().any(char::is_control) {
        return Err(format!("handoff_control_chars: --{flag}"));
    }
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("handoff_{flag}_empty: --{flag} is required"));
    }
    check_text(
        &format!("--{flag}"),
        value,
        MAX_IDENTITY,
        &format!("handoff_{flag}_too_long"),
    )?;
    Ok(value.to_string())
}

/// Role and session must be present and well-formed; the write refuses them otherwise and
/// stores the trimmed values returned here.
pub fn validate_role_session(role: &str, session: &str) -> Result<(String, String), String> {
    Ok((
        normalize_identity("role", role)?,
        normalize_identity("session", session)?,
    ))
}

/// Bounds for one event's items: text ≤ 300 bytes and never blank, at most 20 items, probe ≤
/// 300 bytes, until ≤ 100 bytes and, when it looks like a date, exactly `YYYY-MM-DD`. `sleep`
/// also demands one status word per item and bounds `--why` at 200 bytes; on a snap a status is
/// refused outright. Control characters are refused everywhere (a newline would split a lean
/// row). Every refusal names the item index it is about.
pub fn validate_items(sleep: bool, items: &[HandoffItem]) -> Result<(), String> {
    if items.len() > MAX_ITEMS {
        return Err(format!(
            "handoff_too_many_items: {} items exceeds {MAX_ITEMS}",
            items.len()
        ));
    }
    for (index, item) in items.iter().enumerate() {
        if item.text.trim().is_empty() {
            return Err(format!("handoff_item_empty: item {index} needs text"));
        }
        check_text(
            &format!("item {index} text"),
            &item.text,
            MAX_ITEM_TEXT,
            "handoff_item_too_long",
        )?;
        if let Some(probe) = &item.probe {
            check_text(
                &format!("item {index} probe"),
                probe,
                MAX_PROBE,
                "handoff_probe_too_long",
            )?;
        }
        if let Some(until) = &item.until {
            check_text(
                &format!("item {index} until"),
                until,
                MAX_UNTIL,
                "handoff_until_too_long",
            )?;
            validate_until_shape(index, until)?;
        }
        if let Some(why) = &item.why {
            check_text(
                &format!("item {index} why"),
                why,
                MAX_WHY,
                "handoff_why_too_long",
            )?;
        }
        match (&item.status, sleep) {
            (Some(status), true) if SLEEP_STATUSES.contains(&status.as_str()) => {}
            (Some(_), true) => {
                return Err(format!(
                    "handoff_status_invalid: {} (accepted: {})",
                    item.status.clone().unwrap_or_default(),
                    SLEEP_STATUSES.join("|")
                ))
            }
            (Some(_), false) => {
                return Err("handoff_status_unexpected: status is only for sleep items".into())
            }
            (None, true) => {
                return Err(format!(
                    "handoff_status_required: item {index} needs one of {}",
                    SLEEP_STATUSES.join("|")
                ))
            }
            (None, false) => {}
        }
    }
    Ok(())
}

/// Bounds for a drop's `--why`: 200 bytes, control characters refused.
pub fn validate_why(why: &str) -> Result<(), String> {
    check_text("why", why, MAX_WHY, "handoff_why_too_long")
}
