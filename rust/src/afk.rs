//! Pure core of `cort afk`: the supervisor-presence event model, its fold into a
//! status, the status payload and lean line, and the prompt prefixes that are
//! never the supervisor (§4). Nothing here touches the network or the disk.

use serde_json::{json, Value};

/// Per-text byte bound for `--quote` and `--note`: the #21 zoneout bound, reused
/// rather than restated.
pub const MAX_TEXT_BYTES: usize = crate::zoneout::MAX_TEXT_BYTES;

/// Prompt prefixes that are never the supervisor (§4). The list lives only here
/// and grows only here.
pub const WAKE_PREFIXES: [&str; 2] = ["[claudecat wake]", "[NUC wake]"];

/// Whether `prompt` starts, after leading whitespace, with a [`WAKE_PREFIXES`]
/// entry. A prompt carrying no text is not prefixed (and, for the hook, never a
/// return either, §4).
pub fn is_prefixed(prompt: &str) -> bool {
    let trimmed = prompt.trim_start();
    WAKE_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

/// What the harness or another program sends as a prompt (§11, intercepted 2026-12-10/11):
/// a background task notification (bare, or wrapped as a system notification), a
/// `ScheduleWakeup` replay of its `/loop` line, another session's `SendMessage`, and a
/// background subagent's hand-back (`<agent-message`, reconstructed 2026-12-18 from a stored
/// prompt hash, #35). With
/// [`WAKE_PREFIXES`] these are never the supervisor. A cron firing carries no mark.
pub const MACHINE_PREFIXES: [&str; 5] = [
    "<task-notification>",
    "[SYSTEM NOTIFICATION",
    "/loop",
    "<cross-session-message",
    "<agent-message",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    /// Text that may be the supervisor.
    Return,
    /// The supervisor's explicit return signal (#27): the whole prompt, trimmed
    /// at both ends, is exactly one halfwidth `.`. Stronger than [`Self::Return`]:
    /// an ordinary message only earns a `maybe_back`, this one earns a guarded
    /// `back` for its AFK period. `..`, `.?`, a fullwidth `。` and any wrapped
    /// or prefixed `.` stay ordinary returns or not-returns.
    ExplicitReturn,
    /// Matched the not-a-return list.
    NotAReturn,
    /// Empty or missing text: never a return, and no list entry matched.
    NoText,
}

pub fn return_kind(prompt: &str) -> PromptKind {
    let trimmed = prompt.trim_start();
    if trimmed.is_empty() {
        PromptKind::NoText
    } else if is_prefixed(trimmed) || MACHINE_PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
        PromptKind::NotAReturn
    } else if prompt.trim() == "." {
        PromptKind::ExplicitReturn
    } else {
        PromptKind::Return
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    Away,
    Back,
    MaybeBack,
    /// A kind written by a newer cort. The fold ignores it entirely: it changes
    /// neither the state nor `maybe_back_at`.
    Unknown,
}

/// The kind as it is spelled in a stored row.
pub fn kind_name(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Away => "away",
        EventKind::Back => "back",
        EventKind::MaybeBack => "maybe_back",
        EventKind::Unknown => "unknown",
    }
}

/// A stored kind word; anything this version does not know is [`EventKind::Unknown`].
pub fn parse_kind(raw: &str) -> EventKind {
    match raw {
        "away" => EventKind::Away,
        "back" => EventKind::Back,
        "maybe_back" => EventKind::MaybeBack,
        _ => EventKind::Unknown,
    }
}

/// One `supervisor_presence` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresenceEvent {
    pub id: String,
    pub kind: EventKind,
    pub at_ns: i128,
    pub until_ns: Option<i128>,
    pub note: Option<String>,
    pub quote: Option<String>,
    pub host: Option<String>,
    pub session: Option<String>,
    pub harness: Option<String>,
    pub prompt_sha256: Option<String>,
}

/// The folded fleet-wide state at one instant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub afk: bool,
    /// The newest `away`'s time, when AFK.
    pub since: Option<i128>,
    pub until: Option<i128>,
    pub note: Option<String>,
    /// Newest `maybe_back` after the newest `away`, when AFK.
    pub maybe_back_at: Option<i128>,
    /// AFK with `until` in the past; nothing auto-clears (§3).
    pub overdue: bool,
    /// The newest `away`'s id, when AFK (the `maybe_back` dedup key, §4).
    pub away_id: Option<String>,
    /// The newest `away`/`back`'s `at_ns`, AFK or not; `None` with no state event. Orders
    /// local snapshots ([`crate::afk_snapshot::write`]); never part of the payload.
    pub state_at: Option<i128>,
}

/// Independent optional read carried by recall and wake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PresenceRead {
    Known(Status),
    Dropped,
    Unknown(&'static str),
}

impl PresenceRead {
    pub fn from_rows(rows: &[Vec<crate::remote::Cell>], now_ns: i128) -> Self {
        match crate::afk_store::parse_rows(rows, now_ns) {
            Ok(status) => Self::Known(status),
            Err(_) => Self::Unknown("invalid presence row"),
        }
    }
    pub fn tag(&self) -> &'static str {
        match self {
            Self::Known(status) if status.afk => "afk",
            Self::Known(_) => "present",
            Self::Dropped => "dropped",
            Self::Unknown(_) => "unknown",
        }
    }
    pub fn line(&self) -> Option<String> {
        match self {
            Self::Known(status) => status.hook_line(),
            Self::Dropped => None,
            Self::Unknown(reason) => Some(format!("supervisor: unknown ({reason})")),
        }
    }
    pub fn persist(&self, dir: &std::path::Path, read_at_ns: i128) {
        if let Self::Known(status) = self {
            let _ = crate::afk_snapshot::write(dir, status, read_at_ns);
        }
    }
}

impl Status {
    /// Session-start instruction, absent while present. No stored note or quote is printed.
    pub fn hook_line(&self) -> Option<String> {
        self.afk.then(|| {
            let since = self.since.map_or_else(|| "--:--".to_string(), hh_mm);
            let until = match self.until {
                Some(_) if self.overdue => "overdue".to_string(),
                Some(ns) => format!("until {}", hh_mm(ns)),
                None => "no time given".to_string(),
            };
            format!("supervisor AFK since {since} ({until}): file questions with cort question add, do not open a questionnaire, do not stop and wait.")
        })
    }
    fn present() -> Self {
        Status {
            afk: false,
            since: None,
            until: None,
            note: None,
            maybe_back_at: None,
            overdue: false,
            away_id: None,
            state_at: None,
        }
    }

    /// The `-f json` payload (§2), exactly: `afk`, `since`, `until`, `note`,
    /// `maybe_back_at`, `overdue`. Times are RFC3339 (UTC, second precision);
    /// absent values are `null`.
    pub fn payload(&self) -> Value {
        let time = |ns: Option<i128>| ns.map_or(Value::Null, |ns| json!(rfc3339(ns)));
        json!({
            "afk": self.afk,
            "since": time(self.since),
            "until": time(self.until),
            "note": self.note,
            "maybe_back_at": time(self.maybe_back_at),
            "overdue": self.overdue,
        })
    }

    /// The `-f lean` line (§2): `present` only means nobody recorded AFK (§10.3).
    pub fn render_lean(&self) -> String {
        if !self.afk {
            return "supervisor: present (nobody recorded AFK)\n".to_string();
        }
        let since = self.since.map_or_else(|| "--:--".to_string(), hh_mm);
        let tail = match self.until {
            Some(_) if self.overdue => "overdue".to_string(),
            Some(until) => format!("until {}", hh_mm(until)),
            None => "no time given".to_string(),
        };
        format!("supervisor: AFK since {since} ({tail})\n")
    }
}

fn order(e: &PresenceEvent) -> (i128, &str) {
    (e.at_ns, e.id.as_str())
}

/// The `maybe_back` event id for one AFK period, derived from the newest
/// `away`'s id alone (§4): two concurrent writers after the same `away`
/// derive the same id — whatever their prompt hash, clock or machine — so
/// their `INSERT OR IGNORE`s collide in the database and only one row lands.
/// [`fold`] matches on it, so the id is also what ties a `maybe_back` to its period.
pub fn maybe_back_id(away_id: &str) -> String {
    let digest =
        crate::memory::hash(format!("{}\0{away_id}", kind_name(EventKind::MaybeBack)).as_bytes());
    digest[..16].to_string()
}

/// The `back` event id for one AFK period's explicit `.` return (#27), derived
/// from the newest `away`'s id alone like [`maybe_back_id`] but namespaced
/// distinctly, so the two writers' rows never collide with each other: two
/// machines acting on the same `.` after the same `away` derive the same id
/// and only one `back` row lands.
pub fn back_dot_id(away_id: &str) -> String {
    let digest = crate::memory::hash(format!("back_dot\0{away_id}").as_bytes());
    digest[..16].to_string()
}

/// Fold every presence event into the current state (§1): the state comes from
/// the newest `away`/`back` (no such row = present); `maybe_back_at` is the
/// `maybe_back` whose id is derived from that newest `away`, while AFK -- by id and not by
/// clock, because a child of the previous period may write after this `away` landed; an
/// unknown kind is ignored.
pub fn fold(events: Vec<PresenceEvent>, now_ns: i128) -> Status {
    let newest_state = events
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Away | EventKind::Back))
        .max_by_key(|e| order(e));
    let Some(newest) = newest_state else {
        return Status::present();
    };
    if newest.kind == EventKind::Back {
        return Status {
            state_at: Some(newest.at_ns),
            ..Status::present()
        };
    }
    let period = maybe_back_id(&newest.id);
    let maybe_back_at = events
        .iter()
        .filter(|e| e.kind == EventKind::MaybeBack && e.id == period)
        .map(|e| e.at_ns)
        .max();
    let until = newest.until_ns;
    Status {
        afk: true,
        since: Some(newest.at_ns),
        until,
        note: newest.note.clone(),
        maybe_back_at,
        overdue: until.is_some_and(|until| until < now_ns),
        away_id: Some(newest.id.clone()),
        state_at: Some(newest.at_ns),
    }
}

/// RFC3339 in UTC at second precision (`2026-12-10T14:30:00Z`).
pub fn rfc3339(ns: i128) -> String {
    let seconds = ns.div_euclid(1_000_000_000);
    let days = seconds.div_euclid(86_400);
    let tod = seconds.rem_euclid(86_400);
    let Ok(days) = i64::try_from(days) else {
        return format!("{ns}ns");
    };
    let (year, month, day) = crate::measure::civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        tod / 3600,
        tod % 3600 / 60,
        tod % 60
    )
}

/// `HH:MM` in this machine's local zone (the lean line's clock), falling back
/// to the UTC clock of the instant when the zone cannot be resolved.
fn hh_mm(ns: i128) -> String {
    if let Some((_, time)) = crate::remind_snapshot::local_parts(ns) {
        return time;
    }
    let tod = ns.div_euclid(1_000_000_000).rem_euclid(86_400);
    format!("{:02}:{:02}", tod / 3600, tod % 3600 / 60)
}

/// A `--quote`/`--note` refusal: nothing was written. The text is never echoed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub field: &'static str,
    pub message: String,
}

/// The missing-`--quote` refusal (§2): an agent never infers the words.
pub fn quote_required() -> Refusal {
    Refusal {
        code: "afk_quote_required",
        field: "--quote",
        message: "cort afk on/off needs --quote \"<the supervisor's words>\"; an agent never infers that the supervisor left or came back"
            .to_string(),
    }
}

/// Validate one `--quote`/`--note` text (#21 §2.1 rules, via
/// [`crate::zoneout::MAX_TEXT_BYTES`]): the secret screen first on the raw text
/// (the field is named, the text never echoed), then never blank, no control
/// characters or U+2028/U+2029, at most 280 bytes.
pub fn validate_field(field: &'static str, text: &str) -> Result<(), Refusal> {
    let refuse = |code: &'static str, message: String| Refusal {
        code,
        field,
        message,
    };
    if crate::notes::looks_secret(text).is_some() {
        return Err(refuse(
            "afk_secret_refused",
            format!(
                "refused: {field} looks like a secret; nothing was written; rewrite {field} without it"
            ),
        ));
    }
    // The rest of #21 §2.1's text rules, shared with `cort zoneout` rather than copied.
    crate::zoneout::check_text(field, text).map_err(|(suffix, message)| Refusal {
        code: afk_code(suffix),
        field,
        message,
    })
}

/// The `afk_`-prefixed code for a shared text-rule suffix.
fn afk_code(suffix: &str) -> &'static str {
    match suffix {
        "text_empty" => "afk_text_empty",
        "control_chars" => "afk_control_chars",
        "line_separator" => "afk_line_separator",
        _ => "afk_text_too_long",
    }
}

/// The usage-row fields (§6): counts and booleans only, never text.
pub fn row_fields(verb: &str, quoted: bool, until_set: bool, outcome: &str) -> Value {
    json!({
        "v": 1,
        "verb": verb,
        "quoted": quoted,
        "until_set": until_set,
        "outcome": outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str, kind: EventKind, at_ns: i128) -> PresenceEvent {
        PresenceEvent {
            id: id.to_string(),
            kind,
            at_ns,
            until_ns: None,
            note: None,
            quote: None,
            host: None,
            session: None,
            harness: None,
            prompt_sha256: None,
        }
    }

    #[test]
    fn fold_no_rows_is_present() {
        let status = fold(vec![], 100);
        assert!(!status.afk);
        assert_eq!(status.payload()["since"], Value::Null);
    }

    #[test]
    fn fold_newest_state_wins_and_unknown_is_ignored() {
        let mut away = event("a1", EventKind::Away, 200);
        away.until_ns = Some(300);
        away.note = Some("lunch".to_string());
        let unknown = event("z9", EventKind::Unknown, 999);
        let status = fold(vec![away, unknown], 250);
        assert!(status.afk);
        assert_eq!(status.since, Some(200));
        assert_eq!(status.until, Some(300));
        assert_eq!(status.note.as_deref(), Some("lunch"));
        assert!(!status.overdue);
    }
}
