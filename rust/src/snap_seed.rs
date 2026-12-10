//! Pure core of the wake seed (`2026-12-10-wake-compact-defaults-design.md` §3.2, §3.3, and §13
//! item 6, which governs): reading one transcript window for the session's open background work
//! and folding it into the previous seed. Nothing here touches the network, the disk or the
//! clock -- both entry points take `now` as nanoseconds -- and the one machine fact the item text
//! reads is the time zone, through [`crate::remind_snapshot::local_parts`], the same `localtime_r`
//! helper every other local time in cort uses. Storage (§3.1) and the hooks (§3.5) are t3.
//!
//! What counts, per §3.2's verified shapes: a background task starts on an `assistant`
//! `tool_use` with `input.run_in_background == true`, but opens only once the later `user`
//! `tool_result` that is not `is_error` and carries `toolUseResult.backgroundTaskId` names the
//! task; it ends on a system notification line (all four marks: `type: user`,
//! `origin.kind: task-notification`, `promptSource: system`, string content starting with
//! `<task-notification>`) whose `<status>` is one of completed, failed, killed or stopped, or on
//! a `TaskStop` `tool_use` for that id. Ends never need a pairing result. A wake-up starts on a
//! `ScheduleWakeup` `tool_use` with an integer `delaySeconds >= 0` and a non-error result; a
//! later one replaces the earlier, a `stop: true` clears the slot, and the item expires when its
//! fire time passes. Lines of every other `type` are skipped unread. Two non-rules are
//! deliberate: sidechain lines are not filtered (the spec names no such rule), and a
//! `stop: true` is not gated on its result (no end is).

use crate::handoff::MAX_ITEM_TEXT;
use crate::notes;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The local seed file's byte bound (§3.1); [`Seed::cap_bytes`] enforces it on the serialized
/// local form.
pub const MAX_SEED_BYTES: usize = 64 * 1024;

/// One seeded piece of open work. `background` items are keyed by the harness's background task
/// id; a `wakeup` item is the session's one scheduled wake-up, keyed by its `ScheduleWakeup`
/// tool_use id (§13.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemKind {
    Background,
    Wakeup,
}

/// One item of a seed, in the local-file form. The db form ([`Seed::to_db`]) is the same item
/// without `output_path`; `fire_at_ns` is carried there so a seed restored from the database can
/// still expire its wake-ups (§13.6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedItem {
    pub kind: ItemKind,
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fire_at_ns: Option<i64>,
    /// The task's `backgroundOutputPath`, local file only: it never leaves the machine (§3.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
}

/// A session's seed: its open background work as the transcript shows it (§3.1). It is never an
/// adoptable snap item; the sleep at session end copies each item once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seed {
    pub items: Vec<SeedItem>,
}

/// What one [`apply`] did. Returned, never stored (§13.6); t3 copies the numbers into the usage
/// row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Items this apply added to the seed.
    pub seeded: usize,
    /// Starts whose raw description or reason tripped [`notes::looks_secret`] and were dropped.
    pub dropped_secret: usize,
    /// Items whose text was cut to [`MAX_ITEM_TEXT`] bytes.
    pub text_truncated: usize,
    /// Window lines that were not JSON and were skipped.
    pub lines_unparsed: usize,
}

/// A background task start as the window read it: the `tool_use` paired with its
/// `toolUseResult` line (§3.2).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BgStart {
    /// The `tool_use.input.description` the model wrote, when it wrote one (94.2% of calls).
    pub description: Option<String>,
    /// `toolUseResult.backgroundOutputPath` from the same result line.
    pub output_path: Option<String>,
}

/// The window's surviving scheduled wake-up: the last `ScheduleWakeup` whose result was not an
/// error and whose delay was a non-negative integer, minus any later `stop: true` (§3.2, §13.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeupStart {
    /// The `ScheduleWakeup` tool_use id.
    pub id: String,
    /// The tool_use's `input.reason`, when it wrote one.
    pub reason: Option<String>,
    /// The tool_use line's timestamp plus `delaySeconds`.
    pub fire_at_ns: i64,
}

/// What [`scan`] found in one transcript window. Background starts and ends are keyed by task
/// id; the wake-up is one slot, because a later `ScheduleWakeup` replaces the earlier and a
/// `stop: true` clears it. `wakeup_touched` says the window decided that slot -- a start or a
/// stop -- so [`apply`] replaces or clears the previous seed's wake-up instead of carrying it;
/// a wake-up whose fire time has already passed is not carried in `wakeup` at all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub bg_starts: BTreeMap<String, BgStart>,
    pub bg_ends: BTreeSet<String>,
    pub wakeup: Option<WakeupStart>,
    pub wakeup_touched: bool,
    pub lines_unparsed: usize,
}

/// Read one transcript window, line by line, leniently: a line that is not JSON is skipped and
/// counted, and lines of any `type` but `assistant` and `user` are skipped unread, so copies of
/// a notification inside `queue-operation`, `attachment` or `api-request-blob` lines never
/// count. Starts need their pairing line: a background task opens only on the `toolUseResult`
/// that carries its task id, a wake-up only on its non-error result. `TaskStop` and system
/// notifications end tasks without one.
pub fn scan<'a>(window_lines: impl Iterator<Item = &'a str>, now_ns: i64) -> Window {
    let mut window = Window::default();
    // tool_use id -> raw description, waiting for the result that names the task
    let mut pending_bg: HashMap<String, Option<String>> = HashMap::new();
    // tool_use id -> candidate wake-up, waiting for its non-error result
    let mut pending_wakeup: HashMap<String, WakeupStart> = HashMap::new();
    let mut live_wakeup: Option<WakeupStart> = None;
    for line in window_lines {
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => {
                window.lines_unparsed += 1;
                continue;
            }
        };
        let content = value.pointer("/message/content");
        match value.get("type").and_then(|kind| kind.as_str()) {
            Some("assistant") => {
                if let Some(items) = content.and_then(|content| content.as_array()) {
                    for item in items {
                        read_tool_use(
                            item,
                            &value,
                            &mut window,
                            &mut pending_bg,
                            &mut pending_wakeup,
                            &mut live_wakeup,
                        );
                    }
                }
            }
            Some("user") => read_user(
                &value,
                content,
                &mut window,
                &mut pending_bg,
                &mut pending_wakeup,
                &mut live_wakeup,
            ),
            _ => {}
        }
    }
    // A wake-up that has already fired is not open work; `apply` expires carried ones the same
    // way with its own `now`.
    window.wakeup = live_wakeup.filter(|start| start.fire_at_ns > now_ns);
    window
}

/// One `tool_use` of an assistant line: the starts, the `TaskStop` end, and the wake-up slot.
fn read_tool_use(
    item: &serde_json::Value,
    line: &serde_json::Value,
    window: &mut Window,
    pending_bg: &mut HashMap<String, Option<String>>,
    pending_wakeup: &mut HashMap<String, WakeupStart>,
    live_wakeup: &mut Option<WakeupStart>,
) {
    if item.get("type").and_then(|kind| kind.as_str()) != Some("tool_use") {
        return;
    }
    let Some(id) = item.get("id").and_then(|id| id.as_str()) else {
        return;
    };
    let input = item.get("input");
    match item.get("name").and_then(|name| name.as_str()) {
        Some("TaskStop") => {
            if let Some(task) = input
                .and_then(|input| input.get("task_id"))
                .and_then(|task| task.as_str())
            {
                window.bg_ends.insert(task.to_string());
            }
        }
        Some("ScheduleWakeup") => {
            if input
                .and_then(|input| input.get("stop"))
                .and_then(|stop| stop.as_bool())
                == Some(true)
            {
                // A stop needs no result pairing, like every other end (§3.2).
                *live_wakeup = None;
                window.wakeup_touched = true;
                return;
            }
            // A start needs an integer delay >= 0 and a timestamp to fire from; anything else
            // is ignored (§13.6) and replaces nothing.
            let Some(delay) = input
                .and_then(|input| input.get("delaySeconds"))
                .and_then(|delay| delay.as_i64())
                .filter(|delay| *delay >= 0)
            else {
                return;
            };
            let Some(line_ns) = line
                .get("timestamp")
                .and_then(|ts| ts.as_str())
                .and_then(rfc3339_ns)
            else {
                return;
            };
            pending_wakeup.insert(
                id.to_string(),
                WakeupStart {
                    id: id.to_string(),
                    reason: input
                        .and_then(|input| input.get("reason"))
                        .and_then(|reason| reason.as_str())
                        .map(str::to_string),
                    fire_at_ns: line_ns.saturating_add(delay.saturating_mul(1_000_000_000)),
                },
            );
        }
        _ => {
            // Any tool whose input asks to run in the background (Bash is the one that does).
            if input
                .and_then(|input| input.get("run_in_background"))
                .and_then(|flag| flag.as_bool())
                == Some(true)
            {
                pending_bg.insert(
                    id.to_string(),
                    input
                        .and_then(|input| input.get("description"))
                        .and_then(|description| description.as_str())
                        .map(str::to_string),
                );
            }
        }
    }
}

/// One user line: the `tool_result`s that pair with earlier `tool_use`s, and the system
/// notification that ends a task.
fn read_user(
    line: &serde_json::Value,
    content: Option<&serde_json::Value>,
    window: &mut Window,
    pending_bg: &mut HashMap<String, Option<String>>,
    pending_wakeup: &mut HashMap<String, WakeupStart>,
    live_wakeup: &mut Option<WakeupStart>,
) {
    if let Some(items) = content.and_then(|content| content.as_array()) {
        for item in items {
            if item.get("type").and_then(|kind| kind.as_str()) != Some("tool_result") {
                continue;
            }
            let Some(tool_use_id) = item
                .get("tool_use_id")
                .and_then(|id| id.as_str())
                .map(str::to_string)
            else {
                continue;
            };
            if item
                .get("is_error")
                .and_then(|flag| flag.as_bool())
                .unwrap_or(false)
            {
                // An errored result never opens what it answers (§3.2).
                continue;
            }
            let result = line.get("toolUseResult");
            if let Some(task) = result
                .and_then(|result| result.get("backgroundTaskId"))
                .and_then(|task| task.as_str())
            {
                if let Some(description) = pending_bg.remove(&tool_use_id) {
                    window.bg_starts.insert(
                        task.to_string(),
                        BgStart {
                            description,
                            output_path: result
                                .and_then(|result| result.get("backgroundOutputPath"))
                                .and_then(|path| path.as_str())
                                .map(str::to_string),
                        },
                    );
                }
            }
            if let Some(start) = pending_wakeup.remove(&tool_use_id) {
                // Activation, in line order: a later one replaces the earlier (§3.2).
                *live_wakeup = Some(start);
                window.wakeup_touched = true;
            }
        }
    } else if let Some(text) = content.and_then(|content| content.as_str()) {
        // A system notification carries all four marks together (§3.2). A human's paste of the
        // same text has neither `origin.kind` nor `promptSource: system`, so it never counts.
        let notification = text.starts_with("<task-notification>")
            && line.pointer("/origin/kind").and_then(|kind| kind.as_str())
                == Some("task-notification")
            && line.get("promptSource").and_then(|source| source.as_str()) == Some("system");
        if !notification {
            return;
        }
        // No status tag, or one outside the four, ends nothing.
        let ended = tag(text, "status").is_some_and(|status| {
            matches!(
                status.as_str(),
                "completed" | "failed" | "killed" | "stopped"
            )
        });
        if ended {
            if let Some(task) = tag(text, "task-id") {
                window.bg_ends.insert(task);
            }
        }
    }
}

/// Fold the previous seed and one window into the next seed (§3.3): the previous open items
/// minus those whose end appears in the window, plus the window's starts that have no end
/// there, deduped by task id; a wake-up expires once its fire time passes. Text work on a new
/// start follows §13.6's order: [`notes::looks_secret`] on the raw description or reason first
/// (a drop, counted), then control characters stripped (the same `char::is_control` set
/// handoff's write bounds refuse), then the cut to [`MAX_ITEM_TEXT`] bytes at a UTF-8 boundary
/// ending in `…`. Items carried from the previous seed are not reprocessed, so folding the same
/// overlapping window twice is stable.
pub fn apply(prev: &Seed, window: &Window, now_ns: i64) -> (Seed, Counts) {
    let mut counts = Counts {
        lines_unparsed: window.lines_unparsed,
        ..Counts::default()
    };
    // Carried items first, in their own order, so the front of the list is the longest-carried
    // work -- the end `cap_bytes` drops from.
    let mut items: Vec<SeedItem> = Vec::with_capacity(prev.items.len());
    let mut prev_wakeup: Option<SeedItem> = None;
    for item in &prev.items {
        match item.kind {
            ItemKind::Background if window.bg_ends.contains(&item.id) => {}
            ItemKind::Wakeup => prev_wakeup = Some(item.clone()),
            _ => items.push(item.clone()),
        }
    }
    for (task_id, start) in &window.bg_starts {
        if window.bg_ends.contains(task_id) {
            continue;
        }
        if items
            .iter()
            .any(|item| item.kind == ItemKind::Background && &item.id == task_id)
        {
            continue;
        }
        if let Some(item) = make_item(
            ItemKind::Background,
            task_id,
            start.description.as_deref(),
            format!("background {task_id}"),
            None,
            start.output_path.clone(),
            &mut counts,
        ) {
            counts.seeded += 1;
            items.push(item);
        }
    }
    if let Some(item) = wake_up_slot(prev_wakeup.as_ref(), window, now_ns, &mut counts) {
        items.push(item);
    }
    (Seed { items }, counts)
}

/// The seed's single wake-up slot after one window: the window's wake-up when the window decided
/// the slot (it replaces, or its `stop: true` clears, the previous one), else the previous one
/// carried -- expired once `fire_at <= now`. A call re-seen across overlapping windows keeps the
/// item the previous seed already built, uncounted.
fn wake_up_slot(
    prev: Option<&SeedItem>,
    window: &Window,
    now_ns: i64,
    counts: &mut Counts,
) -> Option<SeedItem> {
    if !window.wakeup_touched {
        return prev
            .filter(|item| item.fire_at_ns.is_some_and(|fire| fire > now_ns))
            .cloned();
    }
    let start = window.wakeup.as_ref()?;
    if let Some(item) = prev.filter(|item| item.id == start.id) {
        return item
            .fire_at_ns
            .is_some_and(|fire| fire > now_ns)
            .then(|| item.clone());
    }
    if start.fire_at_ns <= now_ns {
        return None;
    }
    let item = make_item(
        ItemKind::Wakeup,
        &start.id,
        start.reason.as_deref(),
        format!("wake-up at {}", local_hhmm(start.fire_at_ns)),
        Some(start.fire_at_ns),
        None,
        counts,
    )?;
    counts.seeded += 1;
    Some(item)
}

/// Build one item's text (§13.6's order): the secret screen on the raw field first -- whole, so
/// a credential that the byte cut would split is still caught -- then control characters
/// stripped, then the truncation. `None` means the start was dropped.
fn make_item(
    kind: ItemKind,
    id: &str,
    raw: Option<&str>,
    prefix: String,
    fire_at_ns: Option<i64>,
    output_path: Option<String>,
    counts: &mut Counts,
) -> Option<SeedItem> {
    let raw = raw.filter(|raw| !raw.trim().is_empty());
    if raw.and_then(notes::looks_secret).is_some() {
        counts.dropped_secret += 1;
        return None;
    }
    let mut text = match raw {
        Some(raw) => format!("{prefix}: {raw}"),
        None => prefix,
    };
    text = text.chars().filter(|c| !c.is_control()).collect();
    if text.len() > MAX_ITEM_TEXT {
        let mut end = MAX_ITEM_TEXT - 3;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
        counts.text_truncated += 1;
    }
    Some(SeedItem {
        kind,
        id: id.to_string(),
        text,
        fire_at_ns,
        output_path,
    })
}

impl Seed {
    /// The db form of the seed (§13.6): `kind`, `id`, `text` and `fire_at_ns` only, never a
    /// path. t3 embeds it in the `seed` event's body beside `session` and `role`.
    pub fn to_db(&self) -> serde_json::Value {
        serde_json::Value::Array(
            self.items
                .iter()
                .map(|item| {
                    let mut object = serde_json::Map::new();
                    object.insert("kind".into(), serde_json::json!(item.kind));
                    object.insert("id".into(), serde_json::json!(item.id));
                    object.insert("text".into(), serde_json::json!(item.text));
                    if let Some(fire_at_ns) = item.fire_at_ns {
                        object.insert("fire_at_ns".into(), serde_json::json!(fire_at_ns));
                    }
                    serde_json::Value::Object(object)
                })
                .collect(),
        )
    }

    /// Drop the oldest items until the serialized local form fits `max_bytes` (the local file's
    /// bound is [`MAX_SEED_BYTES`], §3.1), and return how many were dropped. Oldest means the
    /// front of `items`: carried items precede this window's starts, so carry age goes first
    /// and the window's starts last.
    pub fn cap_bytes(&mut self, max_bytes: usize) -> usize {
        let mut dropped = 0;
        while !self.items.is_empty()
            && serde_json::to_vec(self).map_or(usize::MAX, |bytes| bytes.len()) > max_bytes
        {
            self.items.remove(0);
            dropped += 1;
        }
        dropped
    }
}

/// `HH:MM` of an instant in this machine's local zone, through the crate's existing
/// `localtime_r` helper, [`crate::remind_snapshot::local_parts`]; off unix, where that helper
/// cannot answer, the raw ns stand in, the same fallback `local_stamp` uses.
fn local_hhmm(ns: i64) -> String {
    crate::remind_snapshot::local_parts(i128::from(ns))
        .map_or_else(|| format!("{ns}ns"), |(_, hhmm)| hhmm)
}

/// `<name>…</name>` inside a notification body: task ids and statuses are single short values,
/// so a plain find is enough.
fn tag(text: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = text.find(&open)? + open.len();
    let end = start + text[start..].find(&close)?;
    Some(text[start..end].to_string())
}

/// An unsigned run of ascii digits as one number.
fn digits(bytes: &[u8]) -> Option<i64> {
    let mut number: i64 = 0;
    for byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        number = number
            .checked_mul(10)?
            .checked_add(i64::from(byte - b'0'))?;
    }
    Some(number)
}

/// Days from 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's `days_from_civil`,
/// the same arithmetic `remind.rs` uses for its dates).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// An RFC 3339 timestamp (`2026-12-10T01:02:03.456Z`; the `±HH:MM` offset form included) as ns
/// since the epoch; `None` for anything else. Transcript timestamps are UTC with millisecond
/// precision; the offset and a longer fraction are read leniently so a shape change degrades to
/// "this wake-up cannot fire" rather than to a parse error.
fn rfc3339_ns(raw: &str) -> Option<i64> {
    let b = raw.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year = digits(b.get(0..4)?)?;
    let month = digits(b.get(5..7)?)? as u32;
    let day = digits(b.get(8..10)?)? as u32;
    let hour = digits(b.get(11..13)?)?;
    let minute = digits(b.get(14..16)?)?;
    let second = digits(b.get(17..19)?)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut at = 19;
    let mut frac_ns = 0i64;
    if b.get(at) == Some(&b'.') {
        let start = at + 1;
        let mut end = start;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
        if end == start {
            return None;
        }
        for (index, byte) in b[start..end].iter().enumerate() {
            if index < 9 {
                frac_ns = frac_ns * 10 + i64::from(byte - b'0');
            }
        }
        for _ in (end - start)..9 {
            frac_ns *= 10;
        }
        at = end;
    }
    let offset_secs: i64 = match b.get(at) {
        Some(b'Z') | Some(b'z') => {
            at += 1;
            0
        }
        Some(sign @ (b'+' | b'-')) => {
            if b.get(at + 3) != Some(&b':') {
                return None;
            }
            let offset_hours = digits(b.get(at + 1..at + 3)?)?;
            let offset_minutes = digits(b.get(at + 4..at + 6)?)?;
            if offset_hours > 23 || offset_minutes > 59 {
                return None;
            }
            at += 6;
            let offset = offset_hours * 3600 + offset_minutes * 60;
            if *sign == b'-' {
                -offset
            } else {
                offset
            }
        }
        _ => return None,
    };
    if at != b.len() {
        return None;
    }
    let secs = days_from_civil(year, month, day)
        .saturating_mul(86_400)
        .saturating_add(hour * 3600 + minute * 60 + second)
        .saturating_sub(offset_secs);
    secs.checked_mul(1_000_000_000)?.checked_add(frac_ns)
}
