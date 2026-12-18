//! Pure strength score over use rows (2c §3–§5, spec
//! `2026-12-13-memory-tiers-phase2c-strength-forgetting-design.md` rev2).
//!
//! Nothing here touches storage, reads a clock, or writes a usage row: decoded use rows and
//! `now_ns` go in, per-entry scores and the candidacy predicate come out. This is the one owner
//! of the score arithmetic — SQL never computes a score (spec §3/§7.1). The fold in
//! `memory_lifecycle` is untouched: its `forgetting_candidate` state is the *time-due* term
//! for long-term entries, and review candidacy here adds the activity veto on top of it
//! (§5.2) — the split §3 pins as `time-due` vs `candidate` (a10). Since #31 a
//! `short_term_expired` entry quiet for the same ≥60d window is a candidate on the same
//! veto terms, without becoming a `forgetting_candidate` fold state.
//!
//! Every constant below is an UNMEASURED placeholder (spec §4.2/A3): until the §10 freeze on
//! real post-t2 hit+use data, a score carries `score_basis=unmeasured` wherever it is shown,
//! candidacy is (long time-due or short-term-expired long-quiet) + activity-veto only — no
//! `THETA` is enforced anywhere — and since
//! the owner reversal of D4 (2026-12-15, spec §4.2) a score also orders explicit layer-2
//! recall below the term-match keys. The freeze gate (#25) governs the constant values only;
//! the recall ordering ships on these placeholders by owner decision.

use crate::memory::MemoryEntry;
use crate::memory_lifecycle::{EntryState, Kind, State};
use crate::memory_tiers::{parse_recorded_ns, DAY_NS, FORGETTING_NS};
use std::collections::{HashMap, HashSet};

/// Half-life in days. UNMEASURED placeholder (spec §4.2): the sketch's 60, restated so the
/// formula is concrete; §10's freeze on real data replaces it, or keeps it marked forever.
pub const HALF_LIFE_DAYS: f64 = 60.0;
/// Weight of a cited `use` row — the reference weight 1.0. UNMEASURED placeholder (§4.2).
pub const W_USE: f64 = 1.0;
/// Weight of an asked `hit` row. UNMEASURED placeholder (§4.2): encodes only "hit < use"
/// (§2.2); the ratio is §10's to measure.
pub const W_HIT: f64 = 0.5;
/// Candidate score ceiling (spec §4.2/§5.2). UNMEASURED and INERT until the §10 freeze:
/// pre-freeze candidacy never consults a score (owner ruling A3). The constant is named here
/// so the freeze swaps one value; `is_candidate` takes `theta: Option<f64>` and callers pass
/// `None` until t6, so no ticket enforces this (or any) θ before real data exists.
pub const THETA: f64 = 0.25;

/// The `score_basis` token every pre-freeze score carries (spec §4.2): JSON field value and
/// the `--lean` header token suffix, so a placeholder can never be mistaken for a reading.
pub const SCORE_BASIS_UNMEASURED: &str = "unmeasured";

/// Why a score may be trusted. Pre-freeze there is exactly one basis (§4.2/A3); t6's freeze
/// drops the markers by removing this from the outputs in the same commit that freezes the
/// constants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScoreBasis {
    /// Placeholder constants, not yet measured on real use data (spec §4.2, A3).
    Unmeasured,
}

impl ScoreBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unmeasured => SCORE_BASIS_UNMEASURED,
        }
    }
}

/// One use-row kind (spec §2.1). Anything else in a stored row is skipped and counted
/// unreadable by `decode_use_rows` — a newer build's kind must not break an older build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UseKind {
    /// `cort memory recall` full-term selection (§2.3): "asked, and answered".
    Hit,
    /// `cort memory use <id>`: "cited/applied in real work" (§2.2).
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

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Use => "use",
        }
    }

    /// This kind's weight in the decayed sum (spec §4.1).
    pub fn weight(self) -> f64 {
        match self {
            Self::Hit => W_HIT,
            Self::Use => W_USE,
        }
    }
}

/// A stored use row as read: `(entry, day, kind)` (spec §1/§3). `day` is the stored
/// `YYYY-MM-DD` text, unvalidated — decoding is `decode_use_rows`' job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UseRow<'a> {
    pub entry: &'a str,
    pub day: &'a str,
    pub kind: &'a str,
}

/// A decoded use row: the day pinned to 00:00:00 UTC as nanoseconds (spec §4.1) — the same
/// instant the score ages from and `last_activity` takes a max over, so the two computations
/// can never disagree about when a trail was laid (§5.1).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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

/// `YYYY-MM-DD` -> 00:00:00 UTC in nanoseconds, or `None` when the text is not a real
/// calendar day in exactly that shape (spec §3: a day that does not parse is unreadable).
/// Validating the month lengths here is what makes `2026-02-31` unreadable rather than a
/// March date in disguise.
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
    // Round-trip through the civil calendar: a normalising parse would hide as a different day.
    let days = crate::measure::days_from_civil(year, month, dom);
    if crate::measure::civil_from_days(days) != (year, month, dom) {
        return None;
    }
    Some(days as i128 * DAY_NS)
}

/// Decode stored rows strict the lifecycle way (spec §3): a row whose day does not parse, or
/// whose kind is not `hit`/`use`, is skipped and counted unreadable; duplicate
/// `(entry, day, kind)` rows collapse before scoring (impossible under the PK, possible in a
/// hand-built fixture), so scoring is total over any input slice.
pub fn decode_use_rows(rows: &[UseRow<'_>]) -> (Vec<DecodedUse>, usize) {
    let mut decoded = Vec::new();
    let mut seen: HashSet<(String, i128, UseKind)> = HashSet::new();
    let mut unreadable = 0;
    for row in rows {
        let parsed = match (UseKind::parse(row.kind), parse_day_ns(row.day)) {
            (Some(kind), Some(day_ns)) => Some((kind, day_ns)),
            _ => None,
        };
        let Some((kind, day_ns)) = parsed else {
            unreadable += 1;
            continue;
        };
        if seen.insert((row.entry.to_string(), day_ns, kind)) {
            decoded.push(DecodedUse {
                entry: row.entry.to_string(),
                day_ns,
                kind,
            });
        }
    }
    (decoded, unreadable)
}

/// Age in fractional days from a pinned day instant to `now_ns`, clamped at ≥ 0 (spec §4.1):
/// a use row written by a machine whose clock runs ahead carries a day boundary after the
/// reader's `t`, and an unclamped negative age would make it worth more than a fresh row.
pub fn age_days(now_ns: i128, day_ns: i128) -> f64 {
    let age = (now_ns.saturating_sub(day_ns) as f64) / (DAY_NS as f64);
    age.max(0.0)
}

/// One entry's strength and trail summary at an instant (spec §3's outputs). The `last_*_ns`
/// fields are pinned-midnight instants of the latest row of that channel (the raw stored day,
/// even when it lies after `now_ns` under clock skew — the clamp lives in `age_days` and in
/// `last_activity`, not in the record of when the trail was laid); `None` when that channel
/// never fired, matching §5.1's "omitted when that channel never fired".
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EntryStrength {
    pub score: f64,
    pub score_basis: ScoreBasis,
    /// Latest row of either kind (§3's `last_used_day`).
    pub last_used_ns: Option<i128>,
    /// Latest `hit`-kind row (§3's `last_hit_day`; §5.1's `last_hit_utc`).
    pub last_hit_ns: Option<i128>,
    /// Latest `use`-kind row (§3's `last_use_day`; §5.1's `last_used_utc`).
    pub last_use_ns: Option<i128>,
}

/// The decayed sum `Σ w(kind) · 2^(−age/H)` over one entry's trail (spec §4.1), at
/// `now_ns`. An empty trail scores 0 with every `last_*` `None`. Monotone decay, recency
/// dominance and the per-day cap (`w_hit + w_use`, PK dedup) are properties of this sum.
pub fn strength(trail: &[DecodedUse], now_ns: i128) -> EntryStrength {
    let mut score = 0.0f64;
    let mut last_used_ns: Option<i128> = None;
    let mut last_hit_ns: Option<i128> = None;
    let mut last_use_ns: Option<i128> = None;
    for row in trail {
        score += row.kind.weight() * 2f64.powf(-age_days(now_ns, row.day_ns) / HALF_LIFE_DAYS);
        last_used_ns = Some(last_used_ns.map_or(row.day_ns, |latest| latest.max(row.day_ns)));
        match row.kind {
            UseKind::Hit => {
                last_hit_ns = Some(last_hit_ns.map_or(row.day_ns, |latest| latest.max(row.day_ns)))
            }
            UseKind::Use => {
                last_use_ns = Some(last_use_ns.map_or(row.day_ns, |latest| latest.max(row.day_ns)))
            }
        }
    }
    EntryStrength {
        score,
        score_basis: ScoreBasis::Unmeasured,
        last_used_ns,
        last_hit_ns,
        last_use_ns,
    }
}

/// The result of scoring a whole-system read (t4's input): per-entry strengths keyed by entry
/// id, plus the rows decoding skipped (spec §3's count; `list` reports it as
/// `use_unreadable=<n>`, §3).
pub struct ScoredUses {
    pub by_entry: HashMap<String, EntryStrength>,
    pub unreadable: usize,
}

/// Decode `rows`, group by entry, and score each entry's trail at `now_ns` (spec §3).
/// Aggregation is by entry alone (§1/D5): the stored-project column is deliberately not an
/// input here.
pub fn score_entries(rows: &[UseRow<'_>], now_ns: i128) -> ScoredUses {
    let (decoded, unreadable) = decode_use_rows(rows);
    let mut trails: HashMap<String, Vec<DecodedUse>> = HashMap::new();
    for row in decoded {
        trails.entry(row.entry.clone()).or_default().push(row);
    }
    let by_entry = trails
        .into_iter()
        .map(|(entry, trail)| (entry, strength(&trail, now_ns)))
        .collect();
    ScoredUses {
        by_entry,
        unreadable,
    }
}

/// `last_activity` (spec §5.1):
/// `max(recorded_at, latest applied promote/restore in history, latest use day)`, from the
/// `EntryState.history` the fold retains and the decoded trail. A use row's instant is its
/// pinned midnight; a row dated after `now_ns` (clock skew) clamps to `now_ns` — "just used",
/// never a future instant. `None` only when `recorded_at` does not parse and neither history
/// nor trail carries an instant.
///
/// "Applied" promote/restore: the fold retains every per-entry event it was handed, but the
/// verb layer only writes transitions `allowed` admits, so a promote/restore present in a
/// stored entry's history is one that was applied when written. A hand-built history could
/// carry an inert one; t4 reads stored histories.
pub fn last_activity(
    entry: &MemoryEntry,
    state: &EntryState,
    trail: &[DecodedUse],
    now_ns: i128,
) -> Option<i128> {
    let recorded = parse_recorded_ns(&entry.recorded_at);
    let fold_activity = state
        .history
        .iter()
        .filter(|event| matches!(event.kind, Kind::Promote | Kind::Restore))
        .filter_map(|event| parse_recorded_ns(&event.recorded_at))
        .max();
    let use_activity = trail.iter().map(|row| row.day_ns.min(now_ns)).max();
    [recorded, fold_activity, use_activity]
        .into_iter()
        .flatten()
        .max()
}

/// The §5.2 activity veto: fresh activity — `last_activity` younger than the shipped `W`
/// (`FORGETTING_NS`, spec §4.2 — reused, never re-invented in 2c) — vetoes candidacy. A
/// missing `last_activity` cannot prove the entry is `W` quiet, so it vetoes too (the fold
/// only calls an entry time-due with a real `last`, so this arm is unreachable from t4's
/// queue; it keeps the predicate total and conservative everywhere else).
pub fn activity_vetoed(last_activity_ns: Option<i128>, now_ns: i128) -> bool {
    match last_activity_ns {
        Some(last) => now_ns.saturating_sub(last) < FORGETTING_NS,
        None => true,
    }
}

/// The §5.2 candidacy predicate, pure form. All of: the fold state is either
/// `forgetting_candidate` (time-due — long-term base, ≥ `W` since fold activity) or
/// `short_term_expired` (#31 — post-epoch shorts never reach the long base, so their only
/// route to candidacy is this arm; the activity veto below is what requires them to have
/// been quiet ≥ `W`); this state gate also excludes every hidden state, Wrong included,
/// and live short/long entries whatever their score. `last_activity` is also ≥ `W` ago
/// (a fresh hit/use vetoes; a missing `last_activity` vetoes too); and — only when a
/// `theta` is passed, which pre-freeze callers must not do (A3) — `score < theta`. The 1b
/// anchor exemption joins here as `and not anchor-confirmed` when 1b ships (§5.2): no anchor
/// state exists today, so there is deliberately no such parameter yet. Fold states do not
/// change: a `short_term_expired` candidate still displays as `short_term_expired`.
pub fn is_candidate(
    state: State,
    last_activity_ns: Option<i128>,
    score: f64,
    theta: Option<f64>,
    now_ns: i128,
) -> bool {
    if !matches!(state, State::ForgettingCandidate | State::ShortTermExpired) {
        return false;
    }
    if activity_vetoed(last_activity_ns, now_ns) {
        return false;
    }
    match theta {
        None => true,
        Some(theta) => score < theta,
    }
}

/// `is_candidate` over a full entry: score and `last_activity` derived from the same trail in
/// this module, so review (t4) cannot compute the two from disagreeing trails. Pre-freeze it
/// passes `theta: None` upstream — score is computed for display and never consulted.
pub fn is_forgetting_candidate(
    entry: &MemoryEntry,
    state: &EntryState,
    trail: &[DecodedUse],
    now_ns: i128,
    theta: Option<f64>,
) -> bool {
    let last = last_activity(entry, state, trail, now_ns);
    let score = strength(trail, now_ns).score;
    is_candidate(state.state, last, score, theta, now_ns)
}

/// Visibility degrade (2026-12-16), window-parameterized since #37 (2026-12-18): an
/// expired short-term entry whose `last_activity` is at least `window_ns` ago is
/// *quiet-expired*. It is the same quiet term candidacy's veto below uses, with the window
/// as a parameter — vetoed iff `now - last < window_ns`, a missing `last_activity` vetoes,
/// so exactly `window_ns` quiet counts — on the same `short_term_expired` state #31
/// admitted. Nothing here changes the fold state, the score, or candidacy; callers only
/// degrade where such an entry shows. SessionStart degrades on `SHORT_TERM_NS` (7 days,
/// #37); every 60-day surface keeps [`is_long_quiet_expired`].
pub fn is_quiet_expired(
    state: State,
    last_activity_ns: Option<i128>,
    now_ns: i128,
    window_ns: i128,
) -> bool {
    let vetoed = match last_activity_ns {
        Some(last) => now_ns.saturating_sub(last) < window_ns,
        None => true,
    };
    state == State::ShortTermExpired && !vetoed
}

/// Visibility degrade (2026-12-16): an expired short-term entry quiet for the whole shipped
/// window `W` (`FORGETTING_NS`, reused — never re-invented) is *long-quiet expired*. It is
/// the same quiet term candidacy's veto below uses, on the same `short_term_expired` state
/// #31 admitted: `activity_vetoed` is the exact boundary (vetoed iff `now - last < W`, and a
/// missing `last_activity` vetoes), so exactly `W` quiet counts. Nothing here changes the
/// fold state, the score, or candidacy — callers only degrade where such an entry shows
/// (explicit recall demotes and marks it; wake marks it; SessionStart excludes on the
/// shorter #37 window instead).
pub fn is_long_quiet_expired(state: State, last_activity_ns: Option<i128>, now_ns: i128) -> bool {
    is_quiet_expired(state, last_activity_ns, now_ns, FORGETTING_NS)
}

/// [`is_quiet_expired`] over a full entry, with `last_activity` and the trail read from
/// the same decoded rows, so every surface computes quiet over one trail and cannot disagree.
pub fn is_quiet_expired_entry(
    entry: &MemoryEntry,
    state: &EntryState,
    trail: &[DecodedUse],
    now_ns: i128,
    window_ns: i128,
) -> bool {
    let last = last_activity(entry, state, trail, now_ns);
    is_quiet_expired(state.state, last, now_ns, window_ns)
}

/// [`is_long_quiet_expired`] over a full entry, with `last_activity` and the trail read from
/// the same decoded rows, so every surface computes quiet over one trail and cannot disagree.
pub fn is_long_quiet_expired_entry(
    entry: &MemoryEntry,
    state: &EntryState,
    trail: &[DecodedUse],
    now_ns: i128,
) -> bool {
    is_quiet_expired_entry(entry, state, trail, now_ns, FORGETTING_NS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_lifecycle::LifecycleEvent;

    const DAY: i128 = DAY_NS;

    /// Midnight UTC of a civil date, computed independently of `parse_day_ns`.
    fn midnight(year: i64, month: i64, dom: i64) -> i128 {
        crate::measure::days_from_civil(year, month, dom) as i128 * DAY
    }

    /// 2026-01-01T00:00:00Z — the fixed `now` most tests age from.
    fn t0() -> i128 {
        midnight(2026, 1, 1)
    }

    fn row<'a>(entry: &'a str, day: &'a str, kind: &'a str) -> UseRow<'a> {
        UseRow { entry, day, kind }
    }

    fn decoded(entry: &str, day_ns: i128, kind: UseKind) -> DecodedUse {
        DecodedUse {
            entry: entry.to_string(),
            day_ns,
            kind,
        }
    }

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-12, "{a} != {b}");
    }

    fn entry(recorded_at_ns: i128) -> MemoryEntry {
        MemoryEntry {
            id: "x".to_string(),
            key: "k".to_string(),
            claim: "c".to_string(),
            source: String::new(),
            source_line: 0,
            source_sha256: String::new(),
            unsourced: true,
            source_line_sha256: None,
            recorded_at: recorded_at_ns.to_string(),
            supersedes: None,
            resolves: Vec::new(),
            recorded_machine: None,
            recorded_machine_source: None,
            origin_project: None,
            origin_entry: None,
            waiting_until: None,
        }
    }

    fn state_with(history: Vec<LifecycleEvent>) -> EntryState {
        EntryState {
            state: State::ForgettingCandidate,
            due_at_ns: None,
            history,
            parent: None,
            tags: Default::default(),
        }
    }

    fn event(id: &str, kind: Kind, at_ns: i128) -> LifecycleEvent {
        LifecycleEvent {
            id: id.to_string(),
            kind,
            entry: Some("x".to_string()),
            superseded_by: None,
            quote: None,
            note: None,
            recorded_at: at_ns.to_string(),
            recorded_machine: None,
            recorded_machine_source: None,
            harness: None,
            parent: None,
            tag: None,
            value: None,
        }
    }

    #[test]
    fn parse_day_ns_pins_midnight_and_rejects_non_days() {
        assert_eq!(parse_day_ns("2026-01-01"), Some(t0()));
        // 2024 is a leap year: Feb 29 is a day. 2026 is not.
        assert_eq!(parse_day_ns("2024-02-29"), Some(midnight(2024, 2, 29)));
        for bad in [
            "2026-02-29",
            "2026-02-31",
            "2026-04-31",
            "2026-13-01",
            "2026-00-01",
            "2026-01-00",
            "2026-01-32",
            "2026-1-01",
            "2026-01-1",
            "2026/01/01",
            "2026-01-01T00:00:00Z",
            "",
            "abcd-ef-gh",
        ] {
            assert_eq!(parse_day_ns(bad), None, "{bad}");
        }
    }

    #[test]
    fn decode_skips_unknown_kinds_and_bad_days_and_collapses_duplicates() {
        let rows = vec![
            row("x", "2025-12-25", "use"),
            row("x", "2025-12-25", "use"), // duplicate: collapses, not unreadable
            row("x", "2025-12-25", "hit"),
            row("x", "2025-12-25", "shown"), // a newer build's kind (D2 reserves the name)
            row("x", "2025-02-31", "use"),
            row("y", "not-a-day", "hit"),
        ];
        let (decoded, unreadable) = decode_use_rows(&rows);
        assert_eq!(unreadable, 3);
        assert_eq!(decoded.len(), 2);
        let scored = strength(&decoded, t0());
        // One use + one hit on the same day, not two uses: duplicates cannot inflate.
        approx(
            scored.score,
            (W_USE + W_HIT) * 2f64.powf(-7.0 / HALF_LIFE_DAYS),
        );
    }

    #[test]
    fn decay_halves_every_half_life_from_the_pinned_midnight() {
        let use_row = decoded("x", t0(), UseKind::Use);
        let hit_row = decoded("x", t0(), UseKind::Hit);
        // At the pinned midnight itself the row is fresh: full weight (a9 boundary).
        approx(strength(std::slice::from_ref(&use_row), t0()).score, 1.0);
        // Exactly one half-life later: half. Two: a quarter.
        approx(
            strength(std::slice::from_ref(&use_row), t0() + 60 * DAY).score,
            0.5,
        );
        approx(
            strength(std::slice::from_ref(&use_row), t0() + 120 * DAY).score,
            0.25,
        );
        // The pin is 00:00, not end-of-day: 36h after midnight the age is 1.5 days.
        approx(
            strength(
                std::slice::from_ref(&use_row),
                t0() + 36 * 3_600 * 1_000_000_000,
            )
            .score,
            2f64.powf(-1.5 / HALF_LIFE_DAYS),
        );
        // use outweighs hit at equal age under the placeholders (a9).
        assert!(
            strength(std::slice::from_ref(&use_row), t0()).score
                > strength(std::slice::from_ref(&hit_row), t0()).score
        );
        approx(strength(std::slice::from_ref(&hit_row), t0()).score, W_HIT);
        // ~0 at any age: ten half-lives is under a thousandth of the reference weight.
        assert!(strength(std::slice::from_ref(&use_row), t0() + 600 * DAY).score < 0.001);
    }

    #[test]
    fn decay_is_monotone_without_new_rows() {
        let trail = vec![
            decoded("x", t0() - 10 * DAY, UseKind::Use),
            decoded("x", t0() - 3 * DAY, UseKind::Hit),
        ];
        let mut previous = f64::INFINITY;
        for offset_days in [0, 1, 7, 30, 60, 365] {
            let score = strength(&trail, t0() + offset_days * DAY).score;
            assert!(score < previous, "not decaying at +{offset_days}d");
            previous = score;
        }
    }

    #[test]
    fn one_days_contribution_is_capped_at_w_hit_plus_w_use() {
        let trail = vec![
            decoded("x", t0(), UseKind::Hit),
            decoded("x", t0(), UseKind::Use),
        ];
        approx(strength(&trail, t0()).score, W_HIT + W_USE);
    }

    #[test]
    fn future_rows_clamp_age_to_zero_and_last_activity_to_now() {
        // A row from a machine whose clock runs ahead: day boundary after `now`.
        let future = decoded("x", t0() + DAY, UseKind::Use);
        let scored = strength(std::slice::from_ref(&future), t0());
        approx(scored.score, W_USE);
        assert_eq!(age_days(t0(), t0() + DAY), 0.0);
        assert_eq!(age_days(t0() + DAY, t0()), 1.0);
        // last_activity clamps the future row to `now` (§5.1), never a future instant.
        let e = entry(t0() - 90 * DAY);
        let last = last_activity(&e, &state_with(vec![]), &[future], t0());
        assert_eq!(last, Some(t0()));
    }

    #[test]
    fn empty_trail_scores_zero_with_no_activity_channels() {
        let scored = strength(&[], t0());
        assert_eq!(scored.score, 0.0);
        assert_eq!(scored.last_used_ns, None);
        assert_eq!(scored.last_hit_ns, None);
        assert_eq!(scored.last_use_ns, None);
        assert_eq!(scored.score_basis, ScoreBasis::Unmeasured);
        assert_eq!(scored.score_basis.as_str(), "unmeasured");
        // ...but the fold side still anchors last_activity at recorded_at.
        let e = entry(t0() - 90 * DAY);
        assert_eq!(
            last_activity(&e, &state_with(vec![]), &[], t0()),
            Some(t0() - 90 * DAY)
        );
    }

    #[test]
    fn last_channels_are_told_apart() {
        let trail = vec![
            decoded("x", t0() - 5 * DAY, UseKind::Use),
            decoded("x", t0() - 2 * DAY, UseKind::Hit),
            decoded("x", t0() - DAY, UseKind::Use),
        ];
        let scored = strength(&trail, t0());
        assert_eq!(scored.last_used_ns, Some(t0() - DAY)); // either kind, latest
        assert_eq!(scored.last_use_ns, Some(t0() - DAY)); // use channel
        assert_eq!(scored.last_hit_ns, Some(t0() - 2 * DAY)); // hit channel
    }

    #[test]
    fn score_entries_groups_by_entry_and_counts_unreadable() {
        let rows = vec![
            row("x", "2026-01-01", "use"),
            row("x", "2025-12-01", "hit"),
            row("y", "2026-01-01", "hit"),
            row("y", "bogus", "use"),
            row("y", "2026-01-01", "peek"),
        ];
        let scored = score_entries(&rows, t0());
        assert_eq!(scored.unreadable, 2);
        assert_eq!(scored.by_entry.len(), 2);
        approx(
            scored.by_entry["x"].score,
            1.0 + W_HIT * 2f64.powf(-31.0 / HALF_LIFE_DAYS),
        );
        approx(scored.by_entry["y"].score, W_HIT);
        assert_eq!(
            scored.by_entry["y"].score_basis.as_str(),
            SCORE_BASIS_UNMEASURED
        );
    }

    #[test]
    fn last_activity_takes_latest_promote_or_restore_over_recorded() {
        let recorded = t0() - 90 * DAY;
        let e = entry(recorded);
        let history = vec![
            event("p", Kind::Promote, t0() - 80 * DAY),
            event("a", Kind::Archive, t0() - 70 * DAY), // not an activity refresh
            event("r", Kind::Restore, t0() - 10 * DAY),
        ];
        let trail = vec![decoded("x", t0() - 30 * DAY, UseKind::Hit)];
        assert_eq!(
            last_activity(&e, &state_with(history), &trail, t0()),
            Some(t0() - 10 * DAY)
        );
        // A use after the restore moves it again.
        let trail = vec![decoded("x", t0() - DAY, UseKind::Use)];
        let e2 = entry(recorded);
        assert_eq!(
            last_activity(&e2, &state_with(vec![]), &trail, t0()),
            Some(t0() - DAY)
        );
    }

    #[test]
    fn activity_veto_boundary_is_exactly_the_shipped_window() {
        // At exactly W ago the veto lifts (the fold's `due <= now` boundary, §5.2).
        assert!(!activity_vetoed(Some(t0() - FORGETTING_NS), t0()));
        assert!(activity_vetoed(Some(t0() - FORGETTING_NS + 1), t0()));
        assert!(activity_vetoed(Some(t0()), t0()));
        assert!(activity_vetoed(None, t0()));
    }

    #[test]
    fn candidacy_is_time_due_plus_veto_only_pre_freeze() {
        let quiet_since = Some(t0() - FORGETTING_NS);
        // a10's pure half: fold time-due, used yesterday -> vetoed, not a candidate.
        assert!(!is_candidate(
            State::ForgettingCandidate,
            Some(t0() - DAY),
            0.0,
            None,
            t0()
        ));
        // Time-due and quiet: candidate — and the score is never consulted pre-freeze (A3),
        // however large.
        assert!(is_candidate(
            State::ForgettingCandidate,
            quiet_since,
            999.0,
            None,
            t0()
        ));
        // Not time-due (and not a long-quiet expired short, #31 below): never a candidate,
        // however quiet or scoreless.
        for state in [
            State::ShortTerm,
            State::LongTerm,
            State::Archived,
            State::Dropped,
            State::Wrong,
        ] {
            assert!(
                !is_candidate(state, quiet_since, 0.0, None, t0()),
                "{state:?}"
            );
        }
        // Predicate shape only (t3 ticket): with a theta supplied — which no pre-freeze
        // caller may do — score < theta joins. These pin the shape, not an enforcement.
        assert!(!is_candidate(
            State::ForgettingCandidate,
            quiet_since,
            1.0,
            Some(THETA),
            t0()
        ));
        assert!(is_candidate(
            State::ForgettingCandidate,
            quiet_since,
            0.1,
            Some(THETA),
            t0()
        ));
    }

    #[test]
    fn short_term_expired_quiet_at_least_w_is_candidate_recent_activity_vetoes() {
        // #31: post-epoch shorts expire into ShortTermExpired and never reach the long
        // base, so a ≥W-quiet expired short is a candidate on the same veto terms.
        let mut expired = state_with(vec![]);
        expired.state = State::ShortTermExpired;
        // Quiet ≥60d with no trail: last_activity is recorded_at, 70d ago.
        let e = entry(t0() - 70 * DAY);
        assert!(is_forgetting_candidate(&e, &expired, &[], t0(), None));
        // Exactly at the window boundary the veto lifts, as for the long path.
        let e = entry(t0() - FORGETTING_NS);
        assert!(is_forgetting_candidate(&e, &expired, &[], t0(), None));
        // A recent hit (trail day <60d ago) vetoes, even though recorded_at is old.
        let e = entry(t0() - 70 * DAY);
        let trail = vec![decoded("x", t0() - DAY, UseKind::Hit)];
        assert!(!is_forgetting_candidate(&e, &expired, &trail, t0(), None));
        // Expired only 8d ago (quiet 8d): not yet ≥W quiet, so never nominated.
        let e = entry(t0() - 8 * DAY);
        assert!(!is_forgetting_candidate(&e, &expired, &[], t0(), None));
        assert!(!is_candidate(
            State::ShortTermExpired,
            Some(t0() - 8 * DAY),
            0.0,
            None,
            t0()
        ));
        // Missing last_activity vetoes (total and conservative, as before).
        assert!(!is_candidate(
            State::ShortTermExpired,
            None,
            0.0,
            None,
            t0()
        ));
        // The pre-freeze theta shape applies to this arm too when supplied.
        assert!(!is_candidate(
            State::ShortTermExpired,
            Some(t0() - FORGETTING_NS),
            1.0,
            Some(THETA),
            t0()
        ));
    }

    #[test]
    fn forgetting_candidate_path_still_vetoed_by_fresh_trail_and_hidden_never() {
        // Existing behavior pinned: the long path's fresh trail still vetoes.
        let mut due = state_with(vec![]);
        due.state = State::ForgettingCandidate;
        let e = entry(t0() - 90 * DAY);
        let trail = vec![decoded("x", t0() - DAY, UseKind::Use)];
        assert!(!is_forgetting_candidate(&e, &due, &trail, t0(), None));
        // ...and quiet is still a candidate.
        assert!(is_forgetting_candidate(&e, &due, &[], t0(), None));
        // Hidden states are never candidates, however quiet (predicate-level; the fold
        // cannot produce a hidden ShortTermExpired, but the gate must not admit them).
        for state in [State::Wrong, State::Archived, State::Dropped] {
            let mut hidden = state_with(vec![]);
            hidden.state = state;
            assert!(
                !is_forgetting_candidate(&e, &hidden, &[], t0(), None),
                "{state:?}"
            );
            assert!(
                !is_candidate(state, Some(t0() - FORGETTING_NS), 0.0, None, t0()),
                "{state:?}"
            );
        }
    }

    #[test]
    fn restored_trail_resumes_aged_through_the_wrong_period() {
        // a21's pure half (§6.3): pre-wrong use rows count again after restore, aged normally
        // through the wrong period; last_activity is the restore instant, so the restored
        // entry is not instantly a candidate on its old trail.
        let recorded = t0() - 200 * DAY;
        let wrong_at = t0() - 120 * DAY;
        let restored_at = t0() - 60 * DAY;
        let trail = vec![decoded("x", wrong_at - 10 * DAY, UseKind::Use)];
        let e = entry(recorded);
        let history = vec![
            event("w", Kind::Wrong, wrong_at),
            event("r", Kind::Restore, restored_at),
        ];
        // At the restore instant the trail has aged 70 days since the use, not the 10 it had
        // when wrong-marked: it rotted while pruned.
        let at_restore = strength(&trail, restored_at).score;
        let at_wrong = strength(&trail, wrong_at).score;
        approx(at_restore, 2f64.powf(-70.0 / HALF_LIFE_DAYS));
        assert!(at_restore < at_wrong);
        // last_activity is the restore instant, and the entry is no candidate then.
        let mut restored = state_with(history);
        restored.state = State::LongTerm;
        assert_eq!(
            last_activity(&e, &restored, &trail, restored_at),
            Some(restored_at)
        );
        assert!(!is_forgetting_candidate(
            &e,
            &restored,
            &trail,
            restored_at,
            None
        ));
        // And 61 days after the restore with no new use, the aged trail's entry goes time-due
        // on this module's terms too (fold state supplied by the caller).
        let mut due = restored.clone();
        due.state = State::ForgettingCandidate;
        assert!(is_forgetting_candidate(
            &e,
            &due,
            &trail,
            restored_at + 61 * DAY,
            None
        ));
    }

    #[test]
    fn long_quiet_expired_is_the_veto_boundary_on_the_expired_state_only() {
        // Exactly W quiet counts (the veto lifts at the boundary, as in candidacy);
        // one nanosecond younger is still vetoed, and a missing last_activity vetoes.
        assert!(is_long_quiet_expired(
            State::ShortTermExpired,
            Some(t0() - FORGETTING_NS),
            t0()
        ));
        assert!(!is_long_quiet_expired(
            State::ShortTermExpired,
            Some(t0() - FORGETTING_NS + 1),
            t0()
        ));
        assert!(!is_long_quiet_expired(State::ShortTermExpired, None, t0()));
        // Only the expired state qualifies, however quiet: live tiers and every hidden
        // state never degrade (hidden entries are already excluded everywhere).
        for state in [
            State::ShortTerm,
            State::LongTerm,
            State::ForgettingCandidate,
            State::Archived,
            State::Dropped,
            State::Wrong,
        ] {
            assert!(
                !is_long_quiet_expired(state, Some(t0() - FORGETTING_NS), t0()),
                "{state:?}"
            );
        }
        // Over a full entry: a recent trail row vetoes even when recorded_at is old.
        let mut expired = state_with(vec![]);
        expired.state = State::ShortTermExpired;
        let e = entry(t0() - 70 * DAY);
        assert!(is_long_quiet_expired_entry(&e, &expired, &[], t0()));
        // Expired only 8d ago (quiet 8d): fresh-expired, never degraded.
        let e8 = entry(t0() - 8 * DAY);
        assert!(!is_long_quiet_expired_entry(&e8, &expired, &[], t0()));
        let trail = vec![decoded("x", t0() - DAY, UseKind::Hit)];
        assert!(!is_long_quiet_expired_entry(&e, &expired, &trail, t0()));
    }

    #[test]
    fn quiet_expired_takes_the_window_as_a_parameter() {
        // #37: the same predicate at two windows. At the 7-day window an expired entry
        // quiet 8 days already counts; exactly 7 days counts (the veto lifts at the
        // boundary); 3 days vetoes. The 60-day wrapper keeps its own boundary, and a
        // missing `last_activity` vetoes at either window.
        let seven = crate::memory_tiers::SHORT_TERM_NS;
        assert!(is_quiet_expired(
            State::ShortTermExpired,
            Some(t0() - 8 * DAY),
            t0(),
            seven
        ));
        assert!(is_quiet_expired(
            State::ShortTermExpired,
            Some(t0() - seven),
            t0(),
            seven
        ));
        assert!(!is_quiet_expired(
            State::ShortTermExpired,
            Some(t0() - seven + 1),
            t0(),
            seven
        ));
        assert!(!is_quiet_expired(
            State::ShortTermExpired,
            Some(t0() - 3 * DAY),
            t0(),
            seven
        ));
        assert!(!is_quiet_expired(
            State::ShortTermExpired,
            None,
            t0(),
            seven
        ));
        // The same instants under the shipped 60-day window: 8 days is fresh there.
        assert!(!is_quiet_expired(
            State::ShortTermExpired,
            Some(t0() - 8 * DAY),
            t0(),
            FORGETTING_NS
        ));
        assert!(is_quiet_expired(
            State::ShortTermExpired,
            Some(t0() - FORGETTING_NS),
            t0(),
            FORGETTING_NS
        ));
        // Only the expired state degrades, whatever the window.
        assert!(!is_quiet_expired(
            State::LongTerm,
            Some(t0() - 8 * DAY),
            t0(),
            seven
        ));
        // Over a full entry the wrapper is the 60-day window, behaviour unchanged (2026-12-16).
        let mut expired = state_with(vec![]);
        expired.state = State::ShortTermExpired;
        let e8 = entry(t0() - 8 * DAY);
        assert!(!is_long_quiet_expired_entry(&e8, &expired, &[], t0()));
        assert!(is_quiet_expired_entry(&e8, &expired, &[], t0(), seven));
        let trail = vec![decoded("x", t0() - 3 * DAY, UseKind::Use)];
        assert!(!is_quiet_expired_entry(&e8, &expired, &trail, t0(), seven));
    }

    #[test]
    fn kinds_round_trip_and_carry_the_placeholder_weights() {
        assert_eq!(UseKind::parse("hit"), Some(UseKind::Hit));
        assert_eq!(UseKind::parse("use"), Some(UseKind::Use));
        assert_eq!(UseKind::parse("shown"), None);
        assert_eq!(UseKind::Hit.as_str(), "hit");
        assert_eq!(UseKind::Use.as_str(), "use");
        assert_eq!(UseKind::Use.weight(), W_USE);
        assert_eq!(UseKind::Hit.weight(), W_HIT);
        const { assert!(W_HIT < W_USE) };
    }
}
