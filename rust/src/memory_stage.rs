//! The one owner of memory stages (#52, 2026-12-31). Memory is judged by being correct, not by
//! being used: an entry is hidden only when it is wrong, replaced or archived by a person; use and
//! time only decide what fits in the session-start summary and what sorts last in a search.
//!
//! Nothing here touches storage or reads a clock: the entry, its folded events, its use trail, the
//! number of versions before it and `now_ns` go in, a stage comes out.

use crate::memory::{MemoryEntry, MemoryLedger};
use crate::memory_lifecycle::{LifecycleView, State};
use crate::memory_tiers::{parse_recorded_ns, DAY_NS};
use std::collections::{HashMap, HashSet};

/// A `short_term` entry's clock is under this many days.
pub const SHORT_TERM_DAYS: i64 = 14;
/// The window the use rule and the third-version rule look back over.
pub const USE_WINDOW_DAYS: i64 = 60;
/// How long past turning rare the (unbuilt) automatic archive would wait, for its measure.
pub const ARCHIVE_TRIAL_DAYS: i64 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UseKind {
    /// `cort memory recall` full-term selection.
    Hit,
    /// `cort memory use <id>`.
    Use,
}

impl UseKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "hit" => Some(Self::Hit),
            "use" => Some(Self::Use),
            _ => None,
        }
    }
}

/// A stored use row as read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UseRow<'a> {
    pub entry: &'a str,
    pub day: &'a str,
    pub kind: &'a str,
}

/// A decoded use row, the day pinned to 00:00:00 UTC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedUse {
    pub entry: String,
    pub day_ns: i128,
    pub kind: UseKind,
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

/// `YYYY-MM-DD` -> 00:00:00 UTC in nanoseconds, or `None` when the text is not a real calendar
/// day in exactly that shape.
pub fn parse_day_ns(day: &str) -> Option<i128> {
    let b = day.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = day.get(range)?;
        if part.bytes().all(|c| c.is_ascii_digit()) {
            part.parse().ok()
        } else {
            None
        }
    };
    let (year, month, dom) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if !(1..=12).contains(&month) || dom < 1 || dom > days_in_month(year, month) {
        return None;
    }
    Some(crate::measure::days_from_civil(year, month, dom) as i128 * DAY_NS)
}

/// Decode stored rows into trails by entry. `None` when any row does not decode: a trail that
/// cannot be read is never read as "no use".
pub fn decode_trails(rows: &[UseRow<'_>]) -> Option<HashMap<String, Vec<DecodedUse>>> {
    let mut trails: HashMap<String, Vec<DecodedUse>> = HashMap::new();
    for row in rows {
        let (kind, day_ns) = (UseKind::parse(row.kind)?, parse_day_ns(row.day)?);
        trails
            .entry(row.entry.to_string())
            .or_default()
            .push(DecodedUse {
                entry: row.entry.to_string(),
                day_ns,
                kind,
            });
    }
    Some(trails)
}

/// Entry id -> the ids it directly superseded or resolved.
pub type Links = HashMap<String, Vec<String>>;

pub fn links_of(ledger: &MemoryLedger) -> Links {
    ledger
        .entries
        .iter()
        .filter_map(|entry| {
            let before: Vec<String> = entry
                .supersedes
                .iter()
                .chain(entry.resolves.iter())
                .cloned()
                .collect();
            (!before.is_empty()).then(|| (entry.id.clone(), before))
        })
        .collect()
}

/// The distinct entries before `id` along `supersedes`/`resolves`.
pub fn revisions_before(links: &Links, id: &str) -> usize {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut queue: Vec<&str> = vec![id];
    while let Some(next) = queue.pop() {
        for before in links.get(next).into_iter().flatten() {
            if before != id && seen.insert(before) {
                queue.push(before);
            }
        }
    }
    seen.len()
}

/// Rules 1-6; the first that matches wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Archived,
    Wrong,
    Dropped,
    LongTerm,
    ShortTerm,
    Rare,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Archived => "archived",
            Self::Wrong => "wrong",
            Self::Dropped => "dropped",
            Self::LongTerm => "long_term",
            Self::ShortTerm => "short_term",
            Self::Rare => "rare",
        }
    }

    pub fn is_hidden(self) -> bool {
        matches!(self, Self::Archived | Self::Wrong | Self::Dropped)
    }
}

/// What a stage is decided from.
pub struct Facts<'a> {
    pub entry: &'a MemoryEntry,
    /// The fold's state: a hidden one, or `Active`.
    pub state: State,
    /// The latest applied `restore`.
    pub restored_ns: Option<i128>,
    pub trail: &'a [DecodedUse],
    /// Entries before this one along `supersedes`/`resolves`.
    pub revisions: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Staged {
    pub stage: Stage,
    /// For a `Rare` entry, how many UTC days it has been rare.
    pub rare_days: Option<i64>,
}

/// The one rule (#52). Everything is counted in whole UTC days, and exactly at a limit is past
/// it. The clock starts at the latest of: recorded, the last used day, the last restore; a use
/// row counts only on a day after the recorded one, and a time in the future counts as today.
pub fn stage(facts: &Facts<'_>, now_ns: i128) -> Staged {
    let fixed = |stage| Staged {
        stage,
        rare_days: None,
    };
    match facts.state {
        State::Archived => return fixed(Stage::Archived),
        State::Wrong => return fixed(Stage::Wrong),
        State::Dropped => return fixed(Stage::Dropped),
        State::Active => {}
    }
    if facts.entry.corrected.is_some() {
        return fixed(Stage::LongTerm);
    }
    if facts.entry.waiting_until.is_some() {
        return fixed(Stage::ShortTerm);
    }
    let day = |ns: i128| ns.div_euclid(DAY_NS);
    let today = day(now_ns);
    let recorded = parse_recorded_ns(&facts.entry.recorded_at).map(|ns| day(ns).min(today));
    // (day, whether a `use` row is among that day's), newest first, one per day.
    let mut used: Vec<(i128, bool)> = facts
        .trail
        .iter()
        .map(|row| (day(row.day_ns).min(today), row.kind == UseKind::Use))
        .filter(|(d, _)| recorded.is_none_or(|r| *d > r))
        .collect();
    used.sort_unstable_by(|a, b| b.cmp(a));
    used.dedup_by_key(|(d, _)| *d);
    let restored = facts.restored_ns.map(|ns| day(ns).min(today));
    // With no readable time at all there is nothing to expire from: never hidden behind `rare`.
    let Some(clock) = [recorded, used.first().map(|(d, _)| *d), restored]
        .into_iter()
        .flatten()
        .max()
    else {
        return fixed(Stage::LongTerm);
    };
    let window = i128::from(USE_WINDOW_DAYS);
    // The last day the use rule still holds is the day before its second used day, or its
    // latest `use`, whichever is older, leaves the window.
    let use_ends = match (used.get(1), used.iter().find(|(_, is_use)| *is_use)) {
        (Some((second, _)), Some((last_use, _))) => Some(second.min(last_use) + window),
        _ => None,
    };
    let third_or_later = facts.revisions >= 2;
    if use_ends.is_some_and(|end| today < end) || (third_or_later && today - clock < window) {
        return fixed(Stage::LongTerm);
    }
    if today - clock < i128::from(SHORT_TERM_DAYS) {
        return fixed(Stage::ShortTerm);
    }
    let by_clock = clock
        + if third_or_later {
            window
        } else {
            i128::from(SHORT_TERM_DAYS)
        };
    let since = use_ends.map_or(by_clock, |end| by_clock.max(end));
    Staged {
        stage: Stage::Rare,
        rare_days: Some(i64::try_from(today - since).unwrap_or(i64::MAX)),
    }
}

/// The stages of a ledger's entries on a lifecycle-enabled project.
#[derive(Clone, Debug, Default)]
pub struct Staging {
    pub stages: HashMap<String, Stage>,
    /// Rare for [`ARCHIVE_TRIAL_DAYS`] or more: what automatic archiving would have hidden.
    pub long_rare: HashSet<String>,
}

impl Staging {
    pub fn get(&self, id: &str) -> Option<Stage> {
        self.stages.get(id).copied()
    }

    pub fn is_rare(&self, id: &str) -> bool {
        self.get(id) == Some(Stage::Rare)
    }
}

/// Sort key below the term-match keys of a search: `rare` last, then `long_term` first.
pub fn rank(stage: Option<Stage>) -> (bool, bool) {
    match stage {
        Some(stage) => (stage == Stage::Rare, stage != Stage::LongTerm),
        None => (false, false),
    }
}

/// Every entry the view holds, staged from its trail. `None` when the view is disabled or a use
/// row does not decode: the caller then shows everything unstaged.
pub fn staging(
    entries: &[MemoryEntry],
    view: &LifecycleView,
    rows: &[(String, String, String)],
    links: &Links,
    now_ns: i128,
) -> Option<Staging> {
    if !view.enabled {
        return None;
    }
    let refs: Vec<UseRow<'_>> = rows
        .iter()
        .map(|(entry, day, kind)| UseRow { entry, day, kind })
        .collect();
    let trails = decode_trails(&refs)?;
    let mut out = Staging::default();
    for entry in entries {
        let Some(folded) = view.entries.get(&entry.id) else {
            continue;
        };
        let staged = stage(
            &Facts {
                entry,
                state: folded.state,
                restored_ns: folded.restored_ns,
                trail: trails.get(&entry.id).map_or(&[][..], Vec::as_slice),
                revisions: revisions_before(links, &entry.id),
            },
            now_ns,
        );
        if staged.rare_days.is_some_and(|n| n >= ARCHIVE_TRIAL_DAYS) {
            out.long_rare.insert(entry.id.clone());
        }
        out.stages.insert(entry.id.clone(), staged.stage);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Noon UTC of a fixed day.
    fn now() -> i128 {
        crate::measure::days_from_civil(2026, 6, 1) as i128 * DAY_NS + DAY_NS / 2
    }

    fn ago(days: i64) -> i128 {
        now() - days as i128 * DAY_NS
    }

    fn entry(recorded_days_ago: i64) -> MemoryEntry {
        serde_json::from_value(serde_json::json!({
            "id": "e1", "key": "k", "claim": "c", "source": ".cort-unsourced/e1",
            "source_line": 1, "source_sha256": "", "unsourced": true,
            "recorded_at": ago(recorded_days_ago).to_string(),
        }))
        .unwrap()
    }

    fn used(days_ago: i64, kind: UseKind) -> DecodedUse {
        DecodedUse {
            entry: "e1".into(),
            day_ns: (ago(days_ago).div_euclid(DAY_NS)) * DAY_NS,
            kind,
        }
    }

    fn of(entry: &MemoryEntry, trail: &[DecodedUse], revisions: usize) -> Staged {
        stage(
            &Facts {
                entry,
                state: State::Active,
                restored_ns: None,
                trail,
                revisions,
            },
            now(),
        )
    }

    #[test]
    fn short_term_under_14_days_rare_at_14() {
        assert_eq!(of(&entry(0), &[], 0).stage, Stage::ShortTerm);
        assert_eq!(of(&entry(13), &[], 0).stage, Stage::ShortTerm);
        assert_eq!(of(&entry(14), &[], 0).stage, Stage::Rare);
    }

    #[test]
    fn days_are_utc_days_not_hours() {
        // 14 UTC days back but fewer than 14 * 24 hours: rare.
        let mut late = entry(0);
        late.recorded_at = (ago(14) + DAY_NS / 2 - 1).to_string();
        assert_eq!(of(&late, &[], 0).stage, Stage::Rare);
    }

    #[test]
    fn last_used_day_restarts_the_clock_and_a_use_on_the_recorded_day_does_not() {
        let e = entry(30);
        assert_eq!(of(&e, &[used(13, UseKind::Hit)], 0).stage, Stage::ShortTerm);
        assert_eq!(of(&e, &[used(14, UseKind::Hit)], 0).stage, Stage::Rare);
        // Same day as recorded: not "used", so two such rows cannot make it long_term.
        let same = [used(30, UseKind::Hit), used(30, UseKind::Use)];
        assert_eq!(of(&e, &same, 0).stage, Stage::Rare);
    }

    #[test]
    fn two_used_days_with_a_use_inside_60_days_is_long_term() {
        let e = entry(200);
        let at = |a, ka, b, kb| of(&e, &[used(a, ka), used(b, kb)], 0).stage;
        use UseKind::{Hit, Use};
        assert_eq!(at(20, Use, 59, Hit), Stage::LongTerm);
        assert_eq!(at(20, Hit, 59, Use), Stage::LongTerm);
        // The second day is exactly at the limit: past it.
        assert_eq!(at(20, Use, 60, Hit), Stage::Rare);
        // The only use is past it.
        assert_eq!(
            of(&e, &[used(20, Hit), used(30, Hit), used(60, Use)], 0).stage,
            Stage::Rare
        );
        // Hits alone never, and one day with both kinds is one day.
        assert_eq!(at(20, Hit, 30, Hit), Stage::Rare);
        assert_eq!(at(20, Use, 20, Hit), Stage::Rare);
    }

    #[test]
    fn third_version_is_long_term_while_its_clock_is_under_60_days() {
        assert_eq!(of(&entry(59), &[], 2).stage, Stage::LongTerm);
        assert_eq!(of(&entry(60), &[], 2).stage, Stage::Rare);
        assert_eq!(of(&entry(59), &[], 1).stage, Stage::Rare);
    }

    #[test]
    fn a_correction_never_expires_and_beats_waiting() {
        let mut e = entry(900);
        e.corrected = Some("no, it is B".into());
        e.waiting_until = Some("2000-01-01".into());
        assert_eq!(of(&e, &[], 0).stage, Stage::LongTerm);
    }

    #[test]
    fn waiting_is_short_term_with_no_expiry() {
        let mut e = entry(900);
        e.waiting_until = Some("2000-01-01".into());
        assert_eq!(of(&e, &[], 0).stage, Stage::ShortTerm);
        // ... even with the use or version rules satisfied.
        assert_eq!(of(&e, &[], 2).stage, Stage::ShortTerm);
    }

    #[test]
    fn hidden_states_win_over_everything_and_use_never_undoes_them() {
        let mut e = entry(1);
        e.corrected = Some("x".into());
        let trail = [used(0, UseKind::Use)];
        for (state, stage_) in [
            (State::Archived, Stage::Archived),
            (State::Wrong, Stage::Wrong),
            (State::Dropped, Stage::Dropped),
        ] {
            let staged = stage(
                &Facts {
                    entry: &e,
                    state,
                    restored_ns: None,
                    trail: &trail,
                    revisions: 5,
                },
                now(),
            );
            assert_eq!(staged.stage, stage_);
        }
    }

    #[test]
    fn restore_restarts_the_clock() {
        let e = entry(100);
        let at = |days| {
            stage(
                &Facts {
                    entry: &e,
                    state: State::Active,
                    restored_ns: Some(ago(days)),
                    trail: &[],
                    revisions: 0,
                },
                now(),
            )
            .stage
        };
        assert_eq!(at(13), Stage::ShortTerm);
        assert_eq!(at(14), Stage::Rare);
    }

    #[test]
    fn a_future_recorded_time_counts_as_now_and_an_unreadable_one_never_expires() {
        assert_eq!(of(&entry(-40), &[], 0).stage, Stage::ShortTerm);
        let mut e = entry(0);
        e.recorded_at = "yesterday".into();
        assert_eq!(of(&e, &[], 0).stage, Stage::LongTerm);
    }

    #[test]
    fn rare_days_count_from_when_it_turned_rare() {
        assert_eq!(of(&entry(14), &[], 0).rare_days, Some(0));
        assert_eq!(of(&entry(73), &[], 0).rare_days, Some(59));
        assert_eq!(of(&entry(74), &[], 0).rare_days, Some(60));
        // A third version turned rare at 60 days, not 14.
        assert_eq!(of(&entry(119), &[], 2).rare_days, Some(59));
        assert_eq!(of(&entry(120), &[], 2).rare_days, Some(60));
        // Long by use until its second day left the window, 5 days ago.
        let trail = [used(20, UseKind::Use), used(65, UseKind::Hit)];
        assert_eq!(of(&entry(200), &trail, 0).rare_days, Some(5));
        assert_eq!(of(&entry(5), &[], 0).rare_days, None);
    }

    #[test]
    fn an_undecodable_row_leaves_no_trail_at_all() {
        let good = UseRow {
            entry: "e1",
            day: "2026-05-01",
            kind: "hit",
        };
        assert!(decode_trails(&[good]).is_some());
        for bad in [("2026-02-31", "hit"), ("2026-05-01", "shown")] {
            let bad = UseRow {
                entry: "e1",
                day: bad.0,
                kind: bad.1,
            };
            assert!(decode_trails(&[good, bad]).is_none());
        }
    }

    #[test]
    fn revisions_count_every_entry_before_along_both_links() {
        let links: Links = [
            ("c".to_string(), vec!["b".to_string()]),
            ("b".to_string(), vec!["a".to_string()]),
            ("r".to_string(), vec!["x".to_string(), "y".to_string()]),
        ]
        .into();
        assert_eq!(revisions_before(&links, "a"), 0);
        assert_eq!(revisions_before(&links, "b"), 1);
        assert_eq!(revisions_before(&links, "c"), 2);
        assert_eq!(revisions_before(&links, "r"), 2);
    }
}
