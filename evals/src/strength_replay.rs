//! `cort-evals strength-replay` — the 2c §10 measurement arm for the strength score: distribution
//! over use rows, the §2.2 exposure contrast, and the freeze gate's verdict, today.
//!
//! Input is a throwaway snapshot copy of the shared database (spec §10: the measurement "runs it
//! against throwaway copies; no real ledger row is written"), opened `SQLITE_OPEN_READ_ONLY` and
//! read for its `project_memory_use` rows only. This module never writes to any database and
//! never freezes a constant: when the gate is met the freeze is a separate human commit (§10
//! outcome (a)); until then every score below is computed by `cort::memory_strength` — the one
//! owner of the formula — at its UNMEASURED placeholder constants, and this report says so in
//! `score_basis` rather than letting a placeholder pass for a reading (A3). Simulated rows are
//! admissible only for the exposure contrast (§10.2), are labelled `simulated` in the output, and
//! never count toward the freeze gate: a provenance of `simulated` zeroes the gate's row count by
//! construction, so no fixture run can wave a freeze through. The residual circularity is stated,
//! not hidden (§10.3): `use` rows are agent assertions, so "sustained use ⇒ useful" partly grades
//! the score against the agents' own say-so — the supersession side of any future backtest
//! labelling is the independent half, and a backtest report must show the two halves separately.
//! If the real data never separates the constants, keeping the markers permanently is a successful
//! outcome of t6 (§10 outcome (b)), not a failed ticket.
//!
//! The gate arithmetic is §10.3's, with its thresholds restated here as the planning values they
//! are (not §4.2 constants): t2 has shipped and its writers have run, the fleet holds ≥ 500 real
//! hit+use rows, and ≥ 4 weeks of real hit+use accumulation have passed since t2 landed
//! (2026-12-14). The row arm counts both kinds by owner decision 2026-12-16 (spec §10.3
//! amendment): explicit `cort memory use` citations were near-zero in practice (use=1, hit=97
//! in the first 4 days) while hits accumulate automatically, so counting only `use` would make
//! the gate unreachable regardless of data quality. Separability analysis over labelled real
//! data is §10.3's backtest proper and is
//! deliberately not built here: on data that cannot have passed the gate it could only grade the
//! placeholders against themselves.

use crate::time::format_utc;
use cort::memory_strength::{
    age_days, decode_use_rows, parse_day_ns, strength, DecodedUse, UseKind, UseRow, HALF_LIFE_DAYS,
    SCORE_BASIS_UNMEASURED, THETA, W_HIT, W_USE,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

/// One nanosecond day, for the gate/calendar arithmetic only — scoring stays `memory_strength`'s.
const DAY_NS: i128 = 86_400 * 1_000_000_000;

/// The day t2 (use collection: the `hit` writer and the `use` verb) landed, commit `36afc9ba`
/// on 2026-12-14 — the day the freeze gate's ≥4-weeks clock starts (§10.3). A pinned literal,
/// not a lookup: the gate is a claim about elapsed real time, and deriving it from whatever
/// checkout happens to run the tool would let a stale tree move the deadline.
pub const T2_LANDED_DAY: &str = "2026-12-14";

/// §10.3's gate thresholds (experiment-design planning values, not §4.2 constants): real
/// hit+use rows the fleet must hold (both kinds, owner decision 2026-12-16; §10.3 as written
/// counted `use`-kind only), and whole weeks of real accumulation since t2.
pub const GATE_ROWS: u64 = 500;
pub const GATE_WEEKS: u64 = 4;
const GATE_DAYS: i64 = (GATE_WEEKS * 7) as i64;

/// Where the snapshot's rows came from. Only `Real` rows may count toward the freeze gate;
/// `Simulated` is the default in the CLI precisely so that a forgotten flag errs toward
/// "not met" instead of toward a freeze on simulation — the failure A3 exists to prevent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provenance {
    /// Rows copied from the production shared database.
    Real,
    /// Hand-built fixture rows. Admissible for the exposure contrast only (§10.2).
    Simulated,
}

impl Provenance {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "real" => Some(Self::Real),
            "simulated" => Some(Self::Simulated),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Real => "real",
            Self::Simulated => "simulated",
        }
    }
}

/// One stored use row as read from the snapshot: `(project, entry, day, kind)` (spec §1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawUseRow {
    pub project: String,
    pub entry: String,
    pub day: String,
    pub kind: String,
}

/// The 16 bytes every SQLite-family database file starts with.
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";

/// Open the `--db` input read-only: a SQLite file, or the SQL text `turso db shell <db> .dump`
/// prints, replayed into memory. `turso db export` is refused by name. It writes tursodb's MVCC
/// format (header version bytes 255, which SQLite rejects as "not a database") and leaves recent
/// rows in a separate `.db-log`, so rewriting the header to open it would silently undercount the
/// gate: 132 of 134 live rows when tried on i51149R3050, 2026-12-16. The second value names the
/// input kind for the report.
fn open_snapshot(path: &Path) -> Result<(rusqlite::Connection, &'static str), String> {
    let at = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let bytes = std::fs::read(path).map_err(|e| at(&e))?;
    if bytes.starts_with(SQLITE_MAGIC) {
        // Offsets 18/19: file format write/read version, 1 (rollback) or 2 (WAL) in SQLite.
        if bytes.get(18..20).is_some_and(|v| v.iter().any(|b| *b > 2)) {
            return Err(at(
                &"a tursodb MVCC file (`turso db export`), which SQLite cannot read and whose \
                  recent rows sit in its .db-log; use `turso db shell <db> .dump > FILE.sql` and \
                  pass that file",
            ));
        }
        return rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map(|conn| (conn, "snapshot_db_read_only"))
        .map_err(|e| at(&format!("cannot open snapshot read-only: {e}")));
    }
    let sql = String::from_utf8(bytes)
        .map_err(|_| at(&"neither a SQLite database nor a SQL text dump"))?;
    if !sql.contains("BEGIN TRANSACTION;") {
        return Err(at(&"neither a SQLite database nor a `.dump` SQL file"));
    }
    let conn = rusqlite::Connection::open_in_memory().map_err(|e| at(&e))?;
    conn.execute_batch(&sql)
        .map_err(|e| at(&format!("cannot replay the SQL dump: {e}")))?;
    // A dump is one BEGIN..COMMIT; still inside it means the file was cut short.
    if !conn.is_autocommit() {
        return Err(at(&"the SQL dump is truncated (no final COMMIT)"));
    }
    Ok((conn, "sql_dump"))
}

/// Read every `project_memory_use` row from a snapshot (see [`open_snapshot`]). A snapshot with no
/// use table (a pre-t2 copy) reads as zero rows with `table_present: false` — §3's posture
/// ("no use, ever"), reported rather than errored, because §10.1's distribution arm is meant to
/// run on snapshots of any age. Any other storage failure is an error naming the path.
pub fn read_snapshot_rows(path: &Path) -> Result<(Vec<RawUseRow>, bool, &'static str), String> {
    let (conn, kind) = open_snapshot(path)?;
    let table_present: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'project_memory_use')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| format!("{}: {e}", path.display()))?
        != 0;
    if !table_present {
        return Ok((Vec::new(), false, kind));
    }
    let mut stmt = conn
        .prepare(
            "SELECT project, entry, day, kind FROM project_memory_use ORDER BY entry, day, kind",
        )
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(RawUseRow {
                project: row.get(0)?,
                entry: row.get(1)?,
                day: row.get(2)?,
                kind: row.get(3)?,
            })
        })
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| format!("{}: {e}", path.display()))?);
    }
    Ok((out, true, kind))
}

/// Nearest-rank quantile over an ascending-sorted slice: rank `ceil(p·n)`, 1-based. `None` on an
/// empty slice, so an empty distribution reports `null`s rather than invented zeros.
fn quantile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (p * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[idx])
}

/// `{count, min, p50, p90, max}` over one distribution, every figure `null` when empty.
fn distribution(mut values: Vec<f64>) -> Value {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    json!({
        "count": values.len(),
        "min": values.first().copied(),
        "p50": quantile(&values, 0.5),
        "p90": quantile(&values, 0.9),
        "max": values.last().copied(),
    })
}

/// `YYYY-MM-DD` for a pinned-midnight instant, through the evals clock formatter.
fn day_of(day_ns: i128) -> String {
    let ms = i64::try_from(day_ns.div_euclid(1_000_000)).unwrap_or(0);
    format_utc(ms)[..10].to_string()
}

/// The §10.3 freeze gate, pure: real hit+use rows (both kinds; owner decision 2026-12-16,
/// amending §10.3's as-written `use`-kind count) and whole days since t2 landed decide it.
/// A `Simulated` provenance zeroes the row count whatever the input held — simulated rows never
/// freeze a constant (§10.2/§10.3) — and says so in `reasons`. `freeze` is `"gate_met"` only
/// when every arm holds; the tool itself never freezes anything either way (the freeze is §10
/// outcome (a)'s separate commit). Exactly-at-threshold counts as met on both arms.
pub fn freeze_gate(decoded_hit_use_rows: u64, days_since_t2: i64, provenance: Provenance) -> Value {
    let rows_real = match provenance {
        Provenance::Real => decoded_hit_use_rows,
        Provenance::Simulated => 0,
    };
    let mut reasons: Vec<String> = Vec::new();
    if provenance == Provenance::Simulated {
        reasons.push(
            "input provenance is simulated: simulated rows never count toward the freeze gate \
             (spec §10.2–§10.3)"
                .to_string(),
        );
    } else if rows_real < GATE_ROWS {
        reasons.push(format!(
            "real hit+use rows {rows_real} < threshold {GATE_ROWS}"
        ));
    }
    if days_since_t2 < GATE_DAYS {
        reasons.push(format!(
            "days since t2 landed ({T2_LANDED_DAY}) {days_since_t2} < {GATE_DAYS} ({GATE_WEEKS} weeks)"
        ));
    }
    let gate_met = reasons.is_empty();
    json!({
        "freeze": if gate_met { "gate_met" } else { "not_met" },
        "gate_met": gate_met,
        "reasons": reasons,
        "rows_real": rows_real,
        "threshold_rows": GATE_ROWS,
        "t2_landed_day": T2_LANDED_DAY,
        "days_since_t2": days_since_t2,
        "weeks_since_t2": days_since_t2 as f64 / 7.0,
        "threshold_weeks": GATE_WEEKS,
    })
}

/// The §2.2 exposure contrast, simulated (a7's shape): two entries start from the same single
/// cited row a year of samples ago. One is thereafter only *shown* — SessionStart exposures write
/// no row (§2.1), so its trail never grows and its score decays monotonically toward 0. The other
/// is cited monthly, so its trail keeps refreshing and its score stays high. Both trails are
/// simulated and scored by `memory_strength::strength` at the placeholder constants; this grades
/// the mechanism (shown ≠ use), not any constant, per §10.2.
fn exposure_audit(now_ns: i128) -> Value {
    let base = now_ns - 360 * DAY_NS;
    let day_of_base = day_of(base);
    let shown_rows = [UseRow {
        entry: "shown-only",
        day: &day_of_base,
        kind: "use",
    }];
    let cited_entry = "cited-monthly";
    let mut cited_days: Vec<String> = Vec::new();
    for k in 0..=12 {
        cited_days.push(day_of(base + k * 30 * DAY_NS));
    }
    let cited_rows: Vec<UseRow<'_>> = cited_days
        .iter()
        .map(|day| UseRow {
            entry: cited_entry,
            day,
            kind: "use",
        })
        .collect();
    let (shown_trail, _) = decode_use_rows(&shown_rows);
    let (cited_trail, _) = decode_use_rows(&cited_rows);
    let mut shown_scores: Vec<f64> = Vec::new();
    for k in 0..=12 {
        let at = base + k * 30 * DAY_NS;
        shown_scores.push(strength(&shown_trail, at).score);
    }
    let cited_final = strength(&cited_trail, now_ns).score;
    let shown_final = shown_scores.last().copied().unwrap_or(0.0);
    let monotone_decay = shown_scores.windows(2).all(|pair| pair[1] < pair[0]);
    let property_holds = monotone_decay && cited_final > shown_final && shown_final < 0.05;
    json!({
        "simulated": true,
        "property": "shown-only entries gain no strength; cited entries keep theirs (spec §2.2, a7)",
        "shown_only_first_score": shown_scores.first().copied(),
        "shown_only_final_score": shown_final,
        "shown_only_monotone_decay": monotone_decay,
        "cited_final_score": cited_final,
        "property_holds": property_holds,
        "samples": shown_scores.len(),
    })
}

/// Build the full `strength-replay` report over one snapshot's rows at `now_ns`. Scoring is
/// `memory_strength`'s alone (`decode_use_rows` + `strength` per entry; aggregation by entry,
/// §1/D5 — the stored-project column is read for the row count's sake and never scored on). The
/// last-activity distribution is over entries with use rows and uses the use-derived term of
/// §5.1 — the latest use day's age — since a use snapshot carries no ledger rows to fold; the
/// fold side of §10.1's distribution is what `cort memory review` already prints (t4).
pub fn report(rows: &[RawUseRow], provenance: Provenance, now_ns: i128) -> Value {
    let use_refs: Vec<UseRow<'_>> = rows
        .iter()
        .map(|row| UseRow {
            entry: &row.entry,
            day: &row.day,
            kind: &row.kind,
        })
        .collect();
    let (decoded, unreadable) = decode_use_rows(&use_refs);
    let mut trails: HashMap<String, Vec<DecodedUse>> = HashMap::new();
    for row in decoded.iter() {
        trails
            .entry(row.entry.clone())
            .or_default()
            .push(row.clone());
    }
    let mut scores: Vec<f64> = Vec::new();
    let mut last_activity_ages: Vec<f64> = Vec::new();
    for trail in trails.values() {
        let scored = strength(trail, now_ns);
        scores.push(scored.score);
        if let Some(last_used) = scored.last_used_ns {
            last_activity_ages.push(age_days(now_ns, last_used));
        }
    }
    let hit_rows = decoded.iter().filter(|r| r.kind == UseKind::Hit).count();
    let use_kind_rows = decoded.iter().filter(|r| r.kind == UseKind::Use).count();
    let first_day = decoded.iter().map(|r| r.day_ns).min().map(day_of);
    let last_day = decoded.iter().map(|r| r.day_ns).max().map(day_of);
    let t2_ns = parse_day_ns(T2_LANDED_DAY).unwrap_or(0);
    let days_since_t2 = i64::try_from(now_ns.saturating_sub(t2_ns) / DAY_NS).unwrap_or(i64::MIN);
    json!({
        "provenance": provenance.as_str(),
        "simulated": provenance == Provenance::Simulated,
        "score_basis": SCORE_BASIS_UNMEASURED,
        "constants": {
            "status": "unmeasured",
            "half_life_days": HALF_LIFE_DAYS,
            "w_hit": W_HIT,
            "w_use": W_USE,
            "theta": THETA,
        },
        "rows": {
            "raw": rows.len(),
            "decoded": decoded.len(),
            "hit": hit_rows,
            "use": use_kind_rows,
            "unreadable": unreadable,
            "entries_with_use_rows": trails.len(),
            "first_day": first_day,
            "last_day": last_day,
        },
        "score_distribution": distribution(scores),
        "last_activity_age_days_distribution": distribution(last_activity_ages),
        "exposure_audit": exposure_audit(now_ns),
        // The gate counts decoded rows of BOTH kinds under Real provenance (owner decision
        // 2026-12-16); the distribution above still reports hit and use separately.
        "freeze_gate": freeze_gate((hit_rows + use_kind_rows) as u64, days_since_t2, provenance),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cort::memory_strength::{score_entries, HALF_LIFE_DAYS, W_HIT, W_USE};

    fn raw(entry: &str, day: &str, kind: &str) -> RawUseRow {
        RawUseRow {
            project: "p".to_string(),
            entry: entry.to_string(),
            day: day.to_string(),
            kind: kind.to_string(),
        }
    }

    fn now(day: &str) -> i128 {
        parse_day_ns(day).expect("fixture day parses")
    }

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-12, "{a} != {b}");
    }

    /// Single-owner parity: the report's score figures are `memory_strength`'s own, recomputed
    /// here through `score_entries` over the same fixture — a second formula in evals would
    /// show up as a mismatch, which is the point of routing through the product module.
    #[test]
    fn distribution_matches_memory_strength_on_the_same_fixture() {
        let rows = vec![
            raw("a", "2026-12-01", "use"),
            raw("a", "2026-11-01", "hit"),
            raw("b", "2026-12-13", "hit"),
            raw("b", "2026-12-13", "hit"), // duplicate collapses in decode
            raw("b", "bogus", "use"),      // unreadable
            raw("c", "2026-02-31", "peek"), // unreadable
        ];
        let at = now("2026-12-14");
        let report = report(&rows, Provenance::Simulated, at);
        let use_refs: Vec<UseRow<'_>> = rows
            .iter()
            .map(|r| UseRow {
                entry: &r.entry,
                day: &r.day,
                kind: &r.kind,
            })
            .collect();
        let scored = score_entries(&use_refs, at);
        assert_eq!(scored.unreadable, 2);
        let mut expected: Vec<f64> = scored.by_entry.values().map(|s| s.score).collect();
        expected.sort_by(|x, y| x.partial_cmp(y).unwrap());
        let dist = &report["score_distribution"];
        assert_eq!(dist["count"], json!(expected.len()));
        approx(dist["min"].as_f64().unwrap(), expected[0]);
        approx(dist["max"].as_f64().unwrap(), *expected.last().unwrap());
        // Hand-computed spot check, independent of score_entries: `a` is one fresh-ish use
        // (13 days) plus a 43-day-old hit at the 2026-12-14 pin.
        approx(
            scored.by_entry["a"].score,
            W_USE * 2f64.powf(-13.0 / HALF_LIFE_DAYS) + W_HIT * 2f64.powf(-43.0 / HALF_LIFE_DAYS),
        );
        assert_eq!(report["rows"]["unreadable"], json!(2));
        assert_eq!(report["rows"]["entries_with_use_rows"], json!(2));
        assert_eq!(report["rows"]["first_day"], json!("2026-11-01"));
        assert_eq!(report["rows"]["last_day"], json!("2026-12-13"));
    }

    #[test]
    fn exposure_contrast_shown_only_decays_while_cited_stays_high() {
        let audit = exposure_audit(now("2026-12-14"));
        assert_eq!(audit["simulated"], json!(true));
        assert_eq!(audit["property_holds"], json!(true));
        assert_eq!(audit["shown_only_monotone_decay"], json!(true));
        // Shown-only: one 360-day-old use at the final sample — 2^-6 of its start.
        approx(audit["shown_only_first_score"].as_f64().unwrap(), 1.0);
        approx(
            audit["shown_only_final_score"].as_f64().unwrap(),
            2f64.powf(-360.0 / HALF_LIFE_DAYS),
        );
        assert!(
            audit["cited_final_score"].as_f64().unwrap()
                > audit["shown_only_final_score"].as_f64().unwrap()
        );
    }

    #[test]
    fn gate_edges_exactly_at_thresholds() {
        // Exactly 500 hit+use rows and exactly 28 days: met (§10.3's ≥ on both arms, as amended 2026-12-16).
        let met = freeze_gate(500, 28, Provenance::Real);
        assert_eq!(met["gate_met"], json!(true));
        assert_eq!(met["freeze"], json!("gate_met"));
        assert_eq!(met["reasons"], json!([]));
        // One row short, one day short: each arm alone keeps it not met, named in reasons.
        let short_rows = freeze_gate(499, 28, Provenance::Real);
        assert_eq!(short_rows["freeze"], json!("not_met"));
        assert_eq!(short_rows["reasons"].as_array().unwrap().len(), 1);
        let short_days = freeze_gate(500, 27, Provenance::Real);
        assert_eq!(short_days["freeze"], json!("not_met"));
        assert_eq!(short_days["reasons"].as_array().unwrap().len(), 1);
        assert_eq!(short_days["weeks_since_t2"].as_f64().unwrap(), 27.0 / 7.0);
    }

    #[test]
    fn simulated_rows_never_count_toward_the_gate() {
        // Even a fixture holding 10,000 hit+use rows reads 0 real rows and not_met, with the
        // provenance named as the reason — the A3 failure mode (freeze on simulation) cannot
        // be reached by forgetting a flag, because simulated is the CLI default.
        let gate = freeze_gate(10_000, 365, Provenance::Simulated);
        assert_eq!(gate["rows_real"], json!(0));
        assert_eq!(gate["freeze"], json!("not_met"));
        let reasons = gate["reasons"].as_array().unwrap();
        assert_eq!(reasons.len(), 1);
        assert!(
            reasons[0].as_str().unwrap().contains("simulated"),
            "{reasons:?}"
        );
    }

    /// Today's honest verdict, pinned: t2 landed 2026-12-14, so at that pin the weeks arm is
    /// 0 days in and the freeze is `not_met` whatever the rows say — the constants stay
    /// unmeasured and the markers stay (A3). This is the shape a live run prints today.
    #[test]
    fn not_met_shape_at_t2_landing_day() {
        let rows = vec![raw("a", "2026-12-14", "use")];
        let report = report(&rows, Provenance::Simulated, now(T2_LANDED_DAY));
        assert_eq!(report["score_basis"], json!("unmeasured"));
        assert_eq!(report["constants"]["status"], json!("unmeasured"));
        assert_eq!(report["constants"]["half_life_days"], json!(HALF_LIFE_DAYS));
        let gate = &report["freeze_gate"];
        assert_eq!(gate["freeze"], json!("not_met"));
        assert_eq!(gate["days_since_t2"], json!(0));
        assert_eq!(gate["weeks_since_t2"], json!(0.0));
        assert_eq!(gate["t2_landed_day"], json!("2026-12-14"));
        assert!(!gate["reasons"].as_array().unwrap().is_empty());
        assert_eq!(report["exposure_audit"]["simulated"], json!(true));
    }

    #[test]
    fn real_provenance_counts_hit_and_use_rows() {
        // Mixed: one decoded hit (dupes collapse) + one use counts 2 toward the gate
        // (owner decision 2026-12-16: both kinds count, §10.3 amendment).
        let rows: Vec<RawUseRow> = (0..3)
            .map(|_| raw("a", "2026-12-14", "hit"))
            .chain([raw("a", "2026-12-14", "use")])
            .collect();
        let mixed_report = report(&rows, Provenance::Real, now("2026-12-14"));
        assert_eq!(mixed_report["rows"]["hit"], json!(1));
        assert_eq!(mixed_report["rows"]["use"], json!(1));
        assert_eq!(mixed_report["freeze_gate"]["rows_real"], json!(2));
        assert_eq!(mixed_report["freeze_gate"]["threshold_rows"], json!(500));
        // Hit-only: hits alone count now (they accumulate automatically; use citations ≈ 0).
        let hit_only = vec![raw("a", "2026-12-13", "hit"), raw("b", "2026-12-14", "hit")];
        let hit_report = report(&hit_only, Provenance::Real, now("2026-12-14"));
        assert_eq!(hit_report["rows"]["hit"], json!(2));
        assert_eq!(hit_report["freeze_gate"]["rows_real"], json!(2));
        // Use-only: unchanged — a use row still counts 1.
        let use_only = vec![raw("a", "2026-12-14", "use")];
        let use_report = report(&use_only, Provenance::Real, now("2026-12-14"));
        assert_eq!(use_report["rows"]["use"], json!(1));
        assert_eq!(use_report["freeze_gate"]["rows_real"], json!(1));
    }

    #[test]
    fn empty_input_reports_null_distributions_not_zeros() {
        let report = report(&[], Provenance::Real, now("2026-12-14"));
        assert_eq!(report["score_distribution"]["count"], json!(0));
        assert_eq!(report["score_distribution"]["max"], Value::Null);
        assert_eq!(report["rows"]["first_day"], Value::Null);
    }

    #[test]
    fn snapshot_read_is_read_only_and_tolerates_a_missing_table() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("snapshot.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE project_memory_use (project TEXT NOT NULL, entry TEXT NOT NULL, \
                 day TEXT NOT NULL, kind TEXT NOT NULL, PRIMARY KEY (project, entry, day, kind)); \
                 INSERT INTO project_memory_use VALUES ('p','a','2026-12-14','use'),\
                 ('p','a','2026-12-13','hit');",
            )
            .unwrap();
        }
        let (rows, present, _) = read_snapshot_rows(&db_path).unwrap();
        assert!(present);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, "hit"); // ORDER BY entry, day, kind
                                         // The read leaves the file alone: it still opens read-write afterwards.
        let bare = dir.path().join("bare.db");
        // A zero-byte file is what a failed dump leaves behind: refused, never "no use rows".
        std::fs::write(&bare, "").unwrap();
        assert!(read_snapshot_rows(&bare).is_err());
        rusqlite::Connection::open(&bare)
            .unwrap()
            .execute_batch("CREATE TABLE other (x INTEGER)")
            .unwrap();
        let (rows, present, _) = read_snapshot_rows(&bare).unwrap();
        assert!(!present);
        assert!(rows.is_empty());
    }

    #[test]
    fn quantiles_are_nearest_rank() {
        let sorted = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(quantile(&sorted, 0.5), Some(3.0));
        assert_eq!(quantile(&sorted, 0.9), Some(5.0));
        assert_eq!(quantile(&[], 0.5), None);
    }

    #[test]
    fn a_sql_dump_reads_whole_and_a_truncated_or_mvcc_input_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dump.sql");
        let body = "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n\
            CREATE TABLE project_memory_use (project TEXT, entry TEXT, day TEXT, kind TEXT);\n\
            INSERT INTO project_memory_use VALUES('p','a','2026-12-14','hit');\n\
            INSERT INTO project_memory_use VALUES('p','a','2026-12-14','use');\n";
        std::fs::write(&path, format!("{body}COMMIT;\n")).unwrap();
        let (rows, present, kind) = read_snapshot_rows(&path).unwrap();
        assert_eq!((rows.len(), present, kind), (2, true, "sql_dump"));

        // Cut short: a partial count must never reach the gate.
        std::fs::write(&path, body).unwrap();
        let error = read_snapshot_rows(&path).unwrap_err();
        assert!(error.contains("truncated"), "{error}");

        std::fs::write(&path, "not a dump").unwrap();
        assert!(read_snapshot_rows(&path).is_err());

        // `turso db export`: SQLite magic, header version bytes 255.
        let mut mvcc = SQLITE_MAGIC.to_vec();
        mvcc.extend([0x10, 0x00, 0xff, 0xff]);
        mvcc.resize(4096, 0);
        std::fs::write(&path, mvcc).unwrap();
        let error = read_snapshot_rows(&path).unwrap_err();
        assert!(error.contains(".dump"), "{error}");
    }
}
