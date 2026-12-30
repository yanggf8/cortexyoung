//! Pure core of `cort remind`: dated-task event model, dates, fold and write bounds.
//! Nothing here touches the network or the disk.

use crate::question::{self, Dedup};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const NS_PER_SEC: i128 = 1_000_000_000;
const NS_PER_DAY: i128 = 86_400_000_000_000;
const MAX_TEXT: usize = 600;
const MAX_BLOCKS: usize = 64;
const MAX_NOTE: usize = 300;
/// The length limits, in characters, as `--help` states them.
pub const TEXT_LIMIT_CHARS: usize = MAX_TEXT;
pub const BLOCKS_LIMIT_CHARS: usize = MAX_BLOCKS;
pub const NOTE_LIMIT_CHARS: usize = MAX_NOTE;
const MAX_LEAD: u32 = 30;
const NS_PER_HOUR: i128 = 3_600_000_000_000;
const NS_PER_MINUTE: i128 = 60_000_000_000;
/// Days early a date surfaces when no lead was given; a timed reminder surfaces at its instant.
const DEFAULT_DATE_LEAD: u32 = 1;
const DEFAULT_TIMED_LEAD: u32 = 0;
/// What `--on` accepts, for the refusal text.
const ON_FORMS: &str = "YYYY-MM-DD, YYYY-MM-DD±HH:MM, YYYY-MM-DDTHH:MM or YYYY-MM-DDTHH:MM±HH:MM";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventKind {
    Add,
    Defer,
    Close,
    /// A correction of the reminder's text (`edit --text`), carrying the new text and an
    /// optional `--note` saying why. An older cort that does not know `edit` keeps the
    /// original text: its lenient parse reads the row as `Unknown` and changes nothing.
    Edit,
    /// Retracts one earlier note (`note rm <id> <n>`), naming the event and the note's
    /// 1-based position. An older cort reads it as `Unknown` and simply keeps showing
    /// the note.
    #[serde(rename = "note_retract")]
    NoteRetract,
    /// Sets (`wake`) or clears (no `wake`) the window to wake when the reminder is due. An older
    /// cort reads it as `Unknown`: the reminder stands and only its `wake` is not shown.
    Wake,
    /// A kind written by a newer cort. The fold keeps it in its reminder's history (or the
    /// orphans) and lets it change nothing: not the state, the effective date, nor the last
    /// activity.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReminderEvent {
    pub id: String,
    pub kind: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reminder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
    /// The time of day (`21:30`) of a timed reminder; absent on a date. A cort that does not
    /// know the field ignores it and still acts on `due_at`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "string_or_none"
    )]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc_offset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The kept reminder of a `duplicate` close.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<String>,
    /// The newer reminder a `superseded` close points at (issue #12). A cort that does not know
    /// the field ignores it: the struct carries no `deny_unknown_fields`, so an older binary
    /// still parses the body as a close whose reason is the opaque word `superseded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// For a `note_retract`: the id of the event whose note it retracts. Matching is by
    /// this id; [`fold`] falls back to `retract_note` only when it is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retracts: Option<String>,
    /// For a `note_retract`: the retracted note's 1-based position as `list <id>` shows
    /// it (counting every note ever written, retracted ones included, so the number is
    /// stable after a retract).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retract_note: Option<u32>,
    /// The window to wake at the due instant, `<host>/<window>` (claudecat's patrol reads it;
    /// cort only stores it). On an `add` or a `wake`; a value of another type reads as absent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "string_or_none"
    )]
    pub wake: Option<String>,
    pub recorded_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// A remote `at` of another type reads as absent, so one such row stays a date reminder instead
/// of failing the whole read.
fn string_or_none<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Some(s),
        _ => None,
    })
}

/// The kind as it is spelled in a stored body.
pub fn kind_name(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Add => "add",
        EventKind::Defer => "defer",
        EventKind::Close => "close",
        EventKind::Edit => "edit",
        EventKind::NoteRetract => "note_retract",
        EventKind::Wake => "wake",
        EventKind::Unknown => "unknown",
    }
}

/// An add or a defer carries its instant in `due_at`. A remote row of those kinds without a
/// decimal integer there is an error like any known kind whose fields do not parse: letting
/// it through would fold the reminder to the epoch (1970) and mark every read of it overdue.
fn check_due_at(event: &ReminderEvent) -> Result<(), String> {
    let decimal = event
        .due_at
        .as_deref()
        .is_some_and(|raw| raw.parse::<i128>().is_ok());
    if matches!(event.kind, EventKind::Add | EventKind::Defer) && !decimal {
        return Err(format!(
            "remind_due_at_invalid: {} {} needs a decimal due_at",
            kind_name(event.kind),
            event.id
        ));
    }
    Ok(())
}

/// The fields a known kind cannot do without, beyond shapes serde already refuses: an
/// `edit` carries its new text, and a `note_retract` names its target by event id or
/// by position. Refused exactly like a malformed add, defer or close.
fn check_kind_fields(event: &ReminderEvent) -> Result<(), String> {
    check_due_at(event)?;
    match event.kind {
        EventKind::Edit if event.text.is_none() => {
            Err(format!("remind_edit_invalid: edit {} needs text", event.id))
        }
        EventKind::NoteRetract if event.retracts.is_none() && event.retract_note.is_none() => {
            Err(format!(
                "remind_note_retract_invalid: note_retract {} needs a target",
                event.id
            ))
        }
        _ => Ok(()),
    }
}

/// One stored event body. A row of a kind this version does not know is read leniently, so a
/// newer cort's fields cannot break an older one: whatever ids it carries (`reminder`, `of`,
/// `by`) are kept where they are strings. A body that is not JSON, or a known kind whose fields
/// do not parse, is still an error.
pub fn parse_event(body: &str) -> Result<ReminderEvent, String> {
    let error = match serde_json::from_str::<ReminderEvent>(body) {
        Ok(event) => return check_kind_fields(&event).map(|()| event),
        Err(error) => error.to_string(),
    };
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| error.clone())?;
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
    match value.get("kind").and_then(|v| v.as_str()) {
        Some("add" | "defer" | "close" | "edit" | "note_retract" | "wake") | None => {
            return Err(error)
        }
        Some(_) => {}
    }
    let id = text("id").ok_or_else(|| error.clone())?;
    Ok(ReminderEvent {
        id,
        kind: EventKind::Unknown,
        reminder: text("reminder"),
        text: None,
        blocks: None,
        lead: None,
        on: None,
        at: None,
        utc_offset: None,
        due_at: None,
        reason: None,
        of: text("of"),
        by: text("by"),
        note: None,
        retracts: text("retracts"),
        retract_note: value
            .get("retract_note")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        wake: None,
        recorded_at: text("recorded_at").unwrap_or_else(|| "0".to_string()),
        recorded_machine: text("recorded_machine"),
        recorded_machine_source: text("recorded_machine_source"),
        harness: text("harness"),
    })
}

/// The date (always the first ten characters, `YYYY-MM-DD`), the time of day of a timed
/// reminder (`HH:MM`), the offset used and the instant (ns since the epoch) of that time, or of
/// midnight for a date, at that offset. An explicit offset lives only in `utc_offset` and a
/// time only in `at`, never in `on`, so the two spellings of one day compare equal
/// downstream. Every reader compares `now` against `due_at`, so all machines flip at the
/// same instant; the day shown is always `on`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Due {
    pub on: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    pub utc_offset: String,
    pub due_at: i128,
}

impl Due {
    /// What a human or agent reads: [`on_text`].
    pub fn shown(&self) -> String {
        on_text(&self.on, self.at.as_deref(), &self.utc_offset)
    }

    /// The lead of a reminder of this kind when none was given.
    pub fn default_lead(&self) -> u32 {
        match self.at {
            Some(_) => DEFAULT_TIMED_LEAD,
            None => DEFAULT_DATE_LEAD,
        }
    }
}

/// The one way a reminder's date is printed: a date as it is, a timed one as
/// `YYYY-MM-DDTHH:MM±HH:MM`, which `--on` accepts back.
pub fn on_text(on: &str, at: Option<&str>, utc_offset: &str) -> String {
    match at {
        Some(at) => format!("{on}T{at}{utc_offset}"),
        None => on.to_string(),
    }
}

#[cfg(unix)]
use std::os::raw::{c_char, c_int, c_long};

/// `struct tm` for the `mktime` FFI. glibc and macOS lay it out the same way:
/// nine `c_int` fields `tm_sec..tm_isdst`, then `tm_gmtoff: c_long` and
/// `tm_zone: *const c_char` (musl matches). Only the first nine are inputs here; the tail
/// is zeroed so the struct is the size the ABI expects. One function, no libc crate --
/// the same minimal-FFI style as `detach.rs`'s `setsid`.
/// `remind_snapshot` reads local time through the same struct and `localtime_r`.
#[cfg(unix)]
#[repr(C)]
pub(crate) struct Tm {
    pub(crate) tm_sec: c_int,
    pub(crate) tm_min: c_int,
    pub(crate) tm_hour: c_int,
    pub(crate) tm_mday: c_int,
    pub(crate) tm_mon: c_int,
    pub(crate) tm_year: c_int,
    pub(crate) tm_wday: c_int,
    pub(crate) tm_yday: c_int,
    pub(crate) tm_isdst: c_int,
    pub(crate) tm_gmtoff: c_long,
    pub(crate) tm_zone: *const c_char,
}

#[cfg(unix)]
extern "C" {
    fn mktime(tm: *mut Tm) -> c_long;
    pub(crate) fn localtime_r(time: *const c_long, out: *mut Tm) -> *mut Tm;
}

/// Midnight of a calendar date in this machine's local zone, as ns since the epoch.
/// `tm_isdst = -1` makes `mktime` resolve the zone (and DST) for that date, not today's
/// offset. Refused (`remind_offset_unknown`) off unix or when `mktime` cannot answer; the
/// explicit-offset form of `parse_on` works everywhere.
pub fn local_midnight(y: i32, m: u32, d: u32) -> Result<i128, String> {
    local_secs(y, m, d, 0, 0).map(|(secs, _)| i128::from(secs) * NS_PER_SEC)
}

/// Seconds since the epoch of a local wall-clock time, and whether that time exists: in the hour
/// a clock change skips, `mktime` answers another wall clock.
///
/// `time_t` is `c_long` on every target this crate builds for (64-bit Linux and macOS),
/// so the `mktime` result needs no conversion here.
#[cfg(unix)]
fn local_secs(y: i32, m: u32, d: u32, hour: u32, min: u32) -> Result<(i64, bool), String> {
    let mut tm = Tm {
        tm_sec: 0,
        tm_min: min as c_int,
        tm_hour: hour as c_int,
        tm_mday: d as c_int,
        tm_mon: m as c_int - 1,
        tm_year: y - 1900,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: -1,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    };
    // SAFETY: `tm` is a fully initialized `struct tm`; `mktime` reads it through the
    // pointer and normalizes it in place, touching no other memory.
    let secs = unsafe { mktime(&mut tm) };
    if secs == -1 {
        return Err("remind_offset_unknown".to_string());
    }
    let exists = (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min)
        == (
            y - 1900,
            m as c_int - 1,
            d as c_int,
            hour as c_int,
            min as c_int,
        );
    Ok((secs, exists))
}

#[cfg(not(unix))]
fn local_secs(_y: i32, _m: u32, _d: u32, _hour: u32, _min: u32) -> Result<(i64, bool), String> {
    Err("remind_offset_unknown".to_string())
}

/// `+08:00`, `-05:30`, `+00:00`: sign, two-digit hours, two-digit minutes.
pub fn format_offset(seconds: i64) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let abs = seconds.unsigned_abs();
    format!("{}{:02}:{:02}", sign, abs / 3600, abs % 3600 / 60)
}

/// Days from 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(y: i32, m: u32, d: u32) -> i128 {
    let y = i128::from(if m <= 2 { y - 1 } else { y });
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (i128::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i128::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn naive_utc_seconds(y: i32, m: u32, d: u32) -> i128 {
    days_from_civil(y, m, d) * 86_400
}

fn leap(y: i32) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn days_in_month(y: i32, m: u32) -> Option<u32> {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 if leap(y) => Some(29),
        2 => Some(28),
        _ => None,
    }
}

fn two(b: &[u8], at: usize) -> Option<u32> {
    match (b.get(at), b.get(at + 1)) {
        (Some(a), Some(c)) if a.is_ascii_digit() && c.is_ascii_digit() => {
            Some(u32::from(a - b'0') * 10 + u32::from(c - b'0'))
        }
        _ => None,
    }
}

/// `±HH:MM` at the start of `b` as seconds, up to ±14:00, the whole zone range: +14:01..+14:59
/// is refused, and so is any minute past 59.
fn parse_offset(b: &[u8]) -> Option<i64> {
    let sign: i64 = match b.first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hours, minutes) = match (two(b, 1), two(b, 4), b.get(3)) {
        (Some(h), Some(m), Some(b':')) => (h, m),
        _ => return None,
    };
    if minutes > 59 || hours * 60 + minutes > 14 * 60 {
        return None;
    }
    Some(sign * (i64::from(hours) * 3600 + i64::from(minutes) * 60))
}

/// `HH:MM` at the start of `b`, 00:00 to 23:59.
fn parse_time(b: &[u8]) -> Option<(u32, u32)> {
    match (two(b, 0), two(b, 3), b.get(2)) {
        (Some(h), Some(m), Some(b':')) if h < 24 && m < 60 => Some((h, m)),
        _ => None,
    }
}

/// Parse `--on`: `YYYY-MM-DD` (midnight in this machine's local zone, offset reported),
/// `YYYY-MM-DD±HH:MM` (offsets up to ±14:00, `due_at` is pure arithmetic), or either with a
/// time of day, `YYYY-MM-DDTHH:MM` and `YYYY-MM-DDTHH:MM±HH:MM`. In every form `Due.on` is the
/// ten-character date; the offset lives only in `utc_offset` and the time only in `at`. The date
/// must be a real calendar date; anything else is `remind_date_invalid`. A local time a clock
/// change skips is `remind_time_skipped`.
pub fn parse_on(raw: &str) -> Result<Due, String> {
    let invalid = || format!("remind_date_invalid: {raw} (accepted: {ON_FORMS})");
    let b = raw.as_bytes();
    // Length 16 is a date with an offset or a date with a time; byte 10 says which.
    let timed = b.get(10) == Some(&b'T');
    if !matches!((b.len(), timed), (10, false) | (16, _) | (22, true)) {
        return Err(invalid());
    }
    let year = two(b, 0)
        .zip(two(b, 2))
        .map(|(hi, lo)| (hi * 100 + lo) as i32); // two digits each, so at most 9999
    let (year, month, day) = match (year, two(b, 5), two(b, 8), b.get(4), b.get(7)) {
        (Some(y), Some(m), Some(d), Some(b'-'), Some(b'-')) => (y, m, d),
        _ => return Err(invalid()),
    };
    let month_days = days_in_month(year, month).ok_or_else(invalid)?;
    if day == 0 || day > month_days {
        return Err(invalid());
    }
    let (hour, minute) = if timed {
        parse_time(&b[11..16]).ok_or_else(invalid)?
    } else {
        (0, 0)
    };
    let naive =
        naive_utc_seconds(year, month, day) + i128::from(hour) * 3600 + i128::from(minute) * 60;
    let on = raw[..10].to_string();
    let at = timed.then(|| raw[11..16].to_string());
    // What follows the date and time: an offset, or nothing for the local zone.
    let rest = &b[if timed { 16 } else { 10 }..];
    if !rest.is_empty() {
        let offset = parse_offset(rest).ok_or_else(invalid)?;
        return Ok(Due {
            on,
            at,
            utc_offset: format_offset(offset),
            due_at: (naive - i128::from(offset)) * NS_PER_SEC,
        });
    }
    let (secs, exists) = local_secs(year, month, day, hour, minute)?;
    // The offset is the difference between that instant and the same wall clock read as UTC.
    let offset = i64::try_from(naive - i128::from(secs)).unwrap_or(0);
    if timed {
        if !exists {
            return Err(format!(
                "remind_time_skipped: {raw} does not exist in this machine's time zone (a clock change skips it)"
            ));
        }
        // `shown` must give `due_at` back, so a zone whose offset has seconds or lies outside
        // ±14:00 needs an explicit offset.
        if parse_offset(format_offset(offset).as_bytes()) != Some(offset) {
            return Err("remind_offset_unknown".to_string());
        }
    }
    Ok(Due {
        on,
        at,
        utc_offset: format_offset(offset),
        due_at: i128::from(secs) * NS_PER_SEC,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Scheduled,
    Upcoming,
    Due,
    Overdue,
    Closed,
}

/// One note of a reminder, as `list <id>` numbers them: `n` counts every note ever
/// written on the reminder (defer, close and edit notes, in event order), retracted
/// ones included, so a position never moves when a note is retracted.
#[derive(Clone, Debug, Serialize)]
pub struct NoteView {
    pub n: u32,
    pub event_id: String,
    pub note: String,
    pub retracted: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Reminder {
    pub add: ReminderEvent,
    pub events: Vec<ReminderEvent>,
    /// The text as it stands: the add's, or the newest `edit` before the close.
    pub text: String,
    /// Every note of the reminder in event order, retracted ones flagged.
    pub notes: Vec<NoteView>,
    /// The newest note that no `note_retract` retracts.
    pub latest_note: Option<String>,
    pub state: State,
    pub effective: Due,
    pub lead: u32,
    /// The window to wake when it is due: the newest `wake` before the close, else the add's.
    pub wake: Option<String>,
    pub label: String,
    pub overdue_days: Option<i64>,
    pub close: Option<ReminderEvent>,
    pub last_activity: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Folded {
    pub reminders: Vec<Reminder>,
    pub orphan_events: Vec<ReminderEvent>,
}

fn ns(event: &ReminderEvent) -> i128 {
    event.recorded_at.parse().unwrap_or(0)
}

/// The label of a closed reminder: the reason, plus the other reminder's id when the close
/// names one (`duplicate of <id8>`, `superseded by <id8>`), so a list row says which reminder
/// won and not only that this one lost. The id is cut to the same eight characters the lean
/// rows print.
fn closed_label(close: &ReminderEvent) -> String {
    let id8 = |id: &str| id.chars().take(8).collect::<String>();
    match (close.reason.as_deref(), &close.of, &close.by) {
        (Some("duplicate"), Some(of), _) => format!("duplicate of {}", id8(of)),
        (Some("superseded"), _, Some(by)) => format!("superseded by {}", id8(by)),
        (Some(reason), _, _) => reason.to_string(),
        (None, _, _) => "closed".to_string(),
    }
}

fn order(a: &ReminderEvent, b: &ReminderEvent) -> std::cmp::Ordering {
    ns(a).cmp(&ns(b)).then_with(|| a.id.cmp(&b.id))
}

/// The due of a stored add or defer. `at` is kept only when date, time and offset are spelled
/// exactly as `parse_on` writes them and name the instant in `due_at`; a row from another
/// machine where they do not (malformed or contradictory) is a date reminder at its instant, so
/// neither field is ever printed unchecked.
fn due_from(event: &ReminderEvent) -> Due {
    let due = Due {
        at: event.at.clone(),
        ..date_from(event)
    };
    match &due.at {
        Some(_) if parse_on(&due.shown()).as_ref() != Ok(&due) => date_from(event),
        _ => due,
    }
}

fn date_from(event: &ReminderEvent) -> Due {
    Due {
        on: event.on.clone().unwrap_or_default(),
        at: None,
        utc_offset: event.utc_offset.clone().unwrap_or_default(),
        due_at: event
            .due_at
            .as_deref()
            .and_then(|raw| raw.parse::<i128>().ok())
            .unwrap_or(0),
    }
}

fn state_at(now_ns: i128, effective: &Due, lead: u32) -> State {
    let visible_at = effective
        .due_at
        .saturating_sub(i128::from(lead) * NS_PER_DAY);
    if now_ns < visible_at {
        State::Scheduled
    } else if now_ns < effective.due_at {
        State::Upcoming
    } else if now_ns < effective.due_at.saturating_add(NS_PER_DAY) {
        State::Due
    } else {
        State::Overdue
    }
}

/// How far away a due instant is: whole days for a date (`tomorrow` for one); for a timed
/// reminder hours under a day and minutes under an hour, all rounded up, and never `tomorrow`.
fn remaining_label(effective: &Due, now_ns: i128) -> String {
    let remaining = effective.due_at.saturating_sub(now_ns);
    let ceil = |unit: i128| remaining.saturating_add(unit - 1) / unit;
    let days = ceil(NS_PER_DAY);
    match effective.at {
        Some(_) if remaining < NS_PER_HOUR => format!("in {}m", ceil(NS_PER_MINUTE)),
        Some(_) if remaining < NS_PER_DAY => format!("in {}h", ceil(NS_PER_HOUR)),
        None if days == 1 => "tomorrow".to_string(),
        _ => format!("in {days}d"),
    }
}

/// The most characters `--wake` and `wake --to` take.
pub const WAKE_LIMIT_CHARS: usize = 128;

/// A window to wake is `<host>/<window>`: ASCII letters, digits, `.`, `_` and `-` around exactly
/// one `/`. Whether such a window is registered is claudecat's to say.
pub fn validate_wake(target: &str) -> Result<(), String> {
    let name = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    if target.len() <= WAKE_LIMIT_CHARS
        && target
            .split_once('/')
            .is_some_and(|(host, window)| name(host) && name(window))
    {
        Ok(())
    } else {
        Err(format!(
            "remind_wake_invalid: a window to wake is <host>/<window>, letters, digits, `.`, `_` \
             and `-` only, at most {WAKE_LIMIT_CHARS} characters"
        ))
    }
}

/// Fold every event of a project into reminders. Non-closed reminders come first, by
/// effective `due_at` ascending then id; closed ones after. A defer or close naming an id
/// that is not in the component is an `orphan_event`, never dropped.
pub fn fold(events: Vec<ReminderEvent>, now_ns: i128) -> Folded {
    let mut adds: Vec<ReminderEvent> = Vec::new();
    let mut rest: Vec<ReminderEvent> = Vec::new();
    for event in events {
        if event.kind == EventKind::Add {
            if !adds.iter().any(|a| a.id == event.id) {
                adds.push(event);
            }
        } else {
            rest.push(event);
        }
    }
    let mut by_reminder: HashMap<String, Vec<ReminderEvent>> = HashMap::new();
    let mut orphan_events = Vec::new();
    for event in rest {
        match event.reminder.clone() {
            Some(r) if adds.iter().any(|a| a.id == r) => {
                by_reminder.entry(r).or_default().push(event)
            }
            _ => orphan_events.push(event),
        }
    }
    orphan_events.sort_by(order);
    let mut reminders: Vec<Reminder> = adds
        .into_iter()
        .map(|add| {
            let mut events = by_reminder.remove(&add.id).unwrap_or_default();
            events.sort_by(order);
            // The first close is final: a defer or a second close that lands after it is
            // kept in the history and changes nothing.
            let close_index = events.iter().position(|e| e.kind == EventKind::Close);
            let close = close_index.map(|i| events[i].clone());
            let newest = events[..close_index.unwrap_or(events.len())]
                .iter()
                .rev()
                .find(|e| e.kind == EventKind::Defer)
                .unwrap_or(&add);
            let effective = due_from(newest);
            // A defer written before defers carried a lead leaves the add's.
            let lead = newest
                .lead
                .or(add.lead)
                .unwrap_or_else(|| effective.default_lead());
            let state = if close.is_some() {
                State::Closed
            } else {
                state_at(now_ns, &effective, lead)
            };
            let (label, overdue_days) = match state {
                State::Closed => (
                    close
                        .as_ref()
                        .map(closed_label)
                        .unwrap_or_else(|| "closed".to_string()),
                    None,
                ),
                // A timed reminder is due for 24 hours from its instant, into the next day.
                State::Due if effective.at.is_some() => ("due".to_string(), None),
                State::Due => ("today".to_string(), None),
                State::Overdue => {
                    let days = i64::try_from(now_ns.saturating_sub(effective.due_at) / NS_PER_DAY)
                        .unwrap_or(i64::MAX);
                    (format!("overdue {days}d"), Some(days))
                }
                State::Scheduled | State::Upcoming => (remaining_label(&effective, now_ns), None),
            };
            let last = events
                .iter()
                .filter(|e| e.kind != EventKind::Unknown)
                .map(ns)
                .chain([ns(&add)])
                .max()
                .unwrap_or(0);
            // The current text is the newest edit before the close (a close is final,
            // exactly as with the effective date); an edit after it stays in the
            // history and changes nothing.
            let mut text = add.text.clone().unwrap_or_default();
            for e in &events[..close_index.unwrap_or(events.len())] {
                if e.kind == EventKind::Edit {
                    if let Some(t) = &e.text {
                        text = t.clone();
                    }
                }
            }
            // As with the text: what lands after the close changes nothing. A value this version
            // would not have written is never handed to a reader that types into a window.
            let mut wake = add.wake.clone().filter(|w| validate_wake(w).is_ok());
            for e in &events[..close_index.unwrap_or(events.len())] {
                if e.kind == EventKind::Wake
                    && e.wake.as_deref().is_none_or(|w| validate_wake(w).is_ok())
                {
                    wake = e.wake.clone();
                }
            }
            // Notes are numbered over every note-bearing event in order, retracted
            // ones included; a retract matches by the event id it names, falling back
            // to the position only when it names none.
            let retracts: Vec<&ReminderEvent> = events
                .iter()
                .filter(|e| e.kind == EventKind::NoteRetract)
                .collect();
            let mut notes: Vec<NoteView> = Vec::new();
            for e in &events {
                let Some(note) = &e.note else { continue };
                let n = notes.len() as u32 + 1;
                let retracted = retracts.iter().any(|r| match &r.retracts {
                    Some(target) => target == &e.id,
                    None => r.retract_note == Some(n),
                });
                notes.push(NoteView {
                    n,
                    event_id: e.id.clone(),
                    note: note.clone(),
                    retracted,
                });
            }
            let latest_note = notes
                .iter()
                .rev()
                .find(|v| !v.retracted)
                .map(|v| v.note.clone());
            Reminder {
                add,
                events,
                text,
                notes,
                latest_note,
                state,
                effective,
                lead,
                wake,
                label,
                overdue_days,
                close,
                last_activity: last.to_string(),
            }
        })
        .collect();
    reminders.sort_by(|a, b| {
        (a.state == State::Closed)
            .cmp(&(b.state == State::Closed))
            .then_with(|| a.effective.due_at.cmp(&b.effective.due_at))
            .then_with(|| a.add.id.cmp(&b.add.id))
    });
    Folded {
        reminders,
        orphan_events,
    }
}

/// Classify a new reminder's text and instant against the folded reminders. `Exists` needs
/// the same term set AND the same effective `due_at` (the instant), in a reminder that is
/// not closed; a half-or-more term overlap is `Similar`; closed reminders never block an
/// add (the same task next month is normal).
pub fn classify(text: &str, due_at: i128, reminders: &[Reminder]) -> Dedup {
    let wanted = question::terms(text);
    if wanted.is_empty() {
        return Dedup::New;
    }
    let exists: Vec<String> = reminders
        .iter()
        .filter(|r| r.state != State::Closed)
        .filter(|r| {
            r.effective.due_at == due_at && {
                let have = question::terms(&r.text);
                have.len() == wanted.len() && wanted.iter().all(|t| have.contains(t))
            }
        })
        .map(|r| r.add.id.clone())
        .collect();
    if !exists.is_empty() {
        return Dedup::Exists(exists);
    }
    let similar: Vec<String> = reminders
        .iter()
        .filter(|r| r.state != State::Closed)
        .filter(|r| {
            let hay = r.text.to_lowercase();
            let hits = wanted.iter().filter(|t| question::occurs(&hay, t)).count();
            hits * 2 >= wanted.len()
        })
        .map(|r| r.add.id.clone())
        .collect();
    if similar.is_empty() {
        Dedup::New
    } else {
        Dedup::Similar(similar)
    }
}

/// A bounds refusal. `TooLong` carries the numbers so the CLI can answer with the
/// structured `remind_too_long` error (`--text is <n> characters; the limit is 600
/// characters`) instead of a `memory_error` frame; every other refusal keeps its
/// code-word message. Lengths are counted in characters (`chars().count()`), never
/// bytes, so 700 CJK characters are 700, not 2,100.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValidationError {
    Message(String),
    TooLong {
        argument: String,
        length: usize,
        limit: usize,
    },
}

impl ValidationError {
    /// The message a too-long refusal carries: `--text is 700 characters; the limit is
    /// 600 characters`. A plain refusal carries its own message.
    pub fn message(&self) -> String {
        match self {
            ValidationError::Message(m) => m.clone(),
            ValidationError::TooLong {
                argument,
                length,
                limit,
            } => format!("{argument} is {length} characters; the limit is {limit} characters"),
        }
    }
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl From<String> for ValidationError {
    fn from(m: String) -> Self {
        ValidationError::Message(m)
    }
}

impl From<&str> for ValidationError {
    fn from(m: &str) -> Self {
        ValidationError::Message(m.to_string())
    }
}

fn check(what: &str, argument: &str, value: &str, max: usize) -> Result<(), ValidationError> {
    if value.chars().any(char::is_control) {
        return Err(format!("remind_control_chars: {what}").into());
    }
    let length = value.chars().count();
    if length > max {
        return Err(ValidationError::TooLong {
            argument: argument.to_string(),
            length,
            limit: max,
        });
    }
    Ok(())
}

/// Bounds for a reminder text: 600 characters, non-blank, no control characters.
/// The same bounds `add` applies to `--text` and `edit` to its new text.
pub fn validate_text(text: &str) -> Result<(), ValidationError> {
    if text.trim().is_empty() {
        return Err("remind_text_empty".into());
    }
    check("text", "--text", text, MAX_TEXT)
}

/// Bounds for `add`: text 600 characters, `blocks` 64, control characters refused, lead
/// 0-30 when given. All lengths are in characters.
pub fn validate_add(
    text: &str,
    blocks: Option<&str>,
    lead: Option<u32>,
) -> Result<(), ValidationError> {
    validate_text(text)?;
    if let Some(b) = blocks {
        check("blocks", "--blocks", b, MAX_BLOCKS)?;
    }
    if let Some(lead) = lead.filter(|lead| *lead > MAX_LEAD) {
        return Err(format!("remind_lead_invalid: {lead} exceeds {MAX_LEAD}").into());
    }
    Ok(())
}

/// Bounds for a defer, close or edit note: 300 characters, control characters refused.
pub fn validate_note(note: &str) -> Result<(), ValidationError> {
    check("note", "--note", note, MAX_NOTE)
}

/// Refuse the past by instant, not by date: a day whose day has not ended at its own
/// offset is still accepted, anywhere in the world. A timed due is past at its instant.
pub fn check_not_past(due: &Due, now_ns: i128) -> Result<(), String> {
    let ends_at = match due.at {
        Some(_) => due.due_at,
        None => due.due_at.saturating_add(NS_PER_DAY),
    };
    if ends_at <= now_ns {
        return Err("remind_date_past".to_string());
    }
    Ok(())
}

/// Resolve a lowercase hex prefix (at least 8 characters) to one reminder id, reusing
/// question's resolution and mapping its refusal words to remind's
/// (`remind_id_too_short`, `remind_not_found`, `remind_id_ambiguous`).
pub fn resolve_prefix<'a>(
    ids: impl Iterator<Item = &'a str>,
    prefix: &str,
) -> Result<String, String> {
    question::resolve_prefix(ids, prefix).map_err(|e| e.replacen("question_", "remind_", 1))
}
