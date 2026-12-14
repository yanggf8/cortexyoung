//! Scan Claude Code transcripts into the measurement store, and print one compaction's detail
//! locally. Message text and paths only ever reach stdout through [`compaction_details`]; the
//! store receives counts and nothing else.

use crate::data_dir::{data_dir, write_atomic};
use crate::measure_progress::{self, Progress};
use crate::measure_store::{
    CompactionRow, ForgettingRow, GateRow, MachineBuild, MeasureStore, QuestionRow, RecallRow,
    RECALL_PHASES,
};
use crate::memory_store::project_from_git_origin;
use crate::telemetry::{
    upload_events_with_progress, upload_health_events_with_progress, UploadInputs,
};
use crate::transcript::{compactions, parse_transcript_bytes, Compaction, Step, WindowDetails};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Per-file `(size, mtime_ms)` seen at the last successful scan, keyed by file path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Watermarks {
    files: BTreeMap<String, (u64, i64)>,
}

impl Watermarks {
    pub fn default_path() -> PathBuf {
        data_dir().join("measure-transcripts.json")
    }

    /// A missing or unreadable file is an empty set: the worst case is a full rescan.
    pub fn load(path: &Path) -> Self {
        let files = fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Watermarks { files }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_string(&self.files).map_err(|e| e.to_string())?;
        write_atomic(path, &text).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanSummary {
    pub files_seen: usize,
    pub files_scanned: usize,
    pub compactions: usize,
    pub skipped_lines: usize,
    pub unknown_type_lines: usize,
    /// What the event upload did (`None` when events are not part of this run). Local only.
    pub events: Option<Value>,
    /// Health upload for this run (`None` for the existing manual record command).
    pub health: Option<Value>,
    pub progress: Option<String>,
    /// Auxiliary build stamp failure, independent of the uploads.
    pub build_stamp_error: Option<String>,
}

impl ScanSummary {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "files_seen": self.files_seen,
            "files_scanned": self.files_scanned,
            "compactions": self.compactions,
            "skipped_lines": self.skipped_lines,
            "unknown_type_lines": self.unknown_type_lines,
        });
        if let Some(events) = &self.events {
            v["events"] = events.clone();
        }
        if let Some(health) = &self.health {
            v["health"] = health.clone();
        }
        if let Some(progress) = &self.progress {
            v["progress"] = json!(progress);
        }
        if let Some(error) = &self.build_stamp_error {
            v["build_stamp_error"] = json!(error);
        }
        v
    }
}

pub fn claude_projects_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|p| !p.is_empty()) {
        return PathBuf::from(dir).join("projects");
    }
    std::env::var_os("HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".claude/projects")
}

struct TranscriptFile {
    path: PathBuf,
    size: u64,
    mtime: SystemTime,
}

impl TranscriptFile {
    /// Millisecond form, kept only for the watermark format; ordering uses `mtime`.
    fn mtime_ms(&self) -> i64 {
        self.mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// `projects_dir/*/*.jsonl` only; `<session>/subagents/` is a directory and never matches.
fn transcript_files(projects_dir: &Path) -> Result<Vec<TranscriptFile>, String> {
    collect_files(projects_dir, true).map(|(files, _)| files)
}

/// Strict (`scan`): any traversal error is returned. Lenient (`show`): unreadable entries are
/// skipped and counted, so one bad sibling cannot hide a readable transcript.
fn collect_files(
    projects_dir: &Path,
    strict: bool,
) -> Result<(Vec<TranscriptFile>, usize), String> {
    let mut out = Vec::new();
    let mut unreadable = 0usize;
    // A missing projects dir is a confirmed absence; any other failure is not.
    let projects = match fs::read_dir(projects_dir) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((out, 0)),
        Err(e) => return Err(format!("cannot read {}: {e}", projects_dir.display())),
    };
    let io = |p: &Path, e: std::io::Error| format!("cannot read {}: {e}", p.display());
    macro_rules! tolerate {
        ($res:expr, $path:expr) => {
            match $res {
                Ok(v) => v,
                Err(e) if strict => return Err(io($path, e)),
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            }
        };
    }
    for project in projects {
        let project = tolerate!(project, projects_dir);
        let ftype = tolerate!(project.file_type(), &project.path());
        if !ftype.is_dir() {
            continue;
        }
        let entries = tolerate!(fs::read_dir(project.path()), &project.path());
        for entry in entries {
            let entry = tolerate!(entry, &project.path());
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let meta = tolerate!(entry.metadata(), &path);
            if !meta.is_file() {
                continue;
            }
            let mtime = tolerate!(meta.modified(), &path);
            out.push(TranscriptFile {
                path,
                size: meta.len(),
                mtime,
            });
        }
    }
    out.sort_by(|a, b| (a.mtime, &a.path).cmp(&(b.mtime, &b.path)));
    Ok((out, unreadable))
}

pub fn scan_transcripts(
    store: &mut dyn MeasureStore,
    projects_dir: &Path,
    marks: &mut Watermarks,
    machine_id: &str,
    progress: &mut Progress,
    progress_path: &Path,
) -> Result<ScanSummary, String> {
    if !progress.compactions_complete {
        return Ok(ScanSummary::default());
    }
    if matches!(fs::metadata(projects_dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(ScanSummary::default());
    }
    let files = transcript_files(projects_dir)?;
    let mut summary = ScanSummary {
        files_seen: files.len(),
        ..ScanSummary::default()
    };
    let mut projects: HashMap<String, Option<String>> = HashMap::new();
    let mut next: BTreeMap<String, (u64, i64)> = BTreeMap::new();
    for file in &files {
        let key = file.path.to_string_lossy().into_owned();
        let stamp = (file.size, file.mtime_ms());
        if marks.files.get(&key) == Some(&stamp) {
            next.insert(key, stamp);
            continue;
        }
        // An unreadable file keeps its old watermark, so the next scan tries it again.
        let Ok(text) = fs::read(&file.path) else {
            if let Some(old) = marks.files.get(&key) {
                next.insert(key, *old);
            }
            continue;
        };
        let parsed = parse_transcript_bytes(&text);
        summary.files_scanned += 1;
        summary.skipped_lines += parsed.skipped_lines;
        summary.unknown_type_lines += parsed.unknown_type_lines;
        for c in compactions(&parsed.steps) {
            if c.boundary.time_ms < crate::telemetry::MEASURE_START_MS {
                continue;
            }
            let owner = progress.compactions.get(&c.boundary.uuid);
            if matches!(owner, Some(s) if *s != c.boundary.session_id) {
                continue;
            }
            let project_id = c.boundary.cwd.as_ref().and_then(|cwd| {
                projects
                    .entry(cwd.clone())
                    .or_insert_with(|| project_from_git_origin(Path::new(cwd)).ok())
                    .clone()
            });
            store.upsert_compaction(&CompactionRow {
                machine_id: machine_id.to_string(),
                boundary_uuid: c.boundary.uuid.clone(),
                session_id: c.boundary.session_id.clone(),
                time_ms: c.boundary.time_ms,
                project_id,
                trigger: c.boundary.trigger.clone(),
                pre_tokens: c.boundary.pre_tokens,
                post_tokens: c.boundary.post_tokens,
                pre: c.pre.counts(),
                post: c.post.counts(),
                post_complete: c.post_complete,
            })?;
            progress
                .compactions
                .insert(c.boundary.uuid.clone(), c.boundary.session_id.clone());
            progress.save(progress_path)?;
            summary.compactions += 1;
        }
        next.insert(key, stamp);
    }
    // Files that disappeared drop out of the watermarks; store rows are never deleted.
    marks.files = next;
    Ok(summary)
}

fn details_json(d: &WindowDetails) -> Value {
    json!({
        "tool_calls": d.tool_calls,
        "rereads": d.rereads,
        "repeated_commands": d.repeated_commands,
        "transcript_lookups": d.transcript_lookups,
        "human_messages": d.human_messages,
        "corrections": d.corrections,
    })
}

fn compaction_json(file: &Path, c: &Compaction) -> Value {
    json!({
        "file": file.to_string_lossy(),
        "uuid": c.boundary.uuid,
        "session_id": c.boundary.session_id,
        "time_ms": c.boundary.time_ms,
        "cwd": c.boundary.cwd,
        "trigger": c.boundary.trigger,
        "pre_tokens": c.boundary.pre_tokens,
        "post_tokens": c.boundary.post_tokens,
        "post_complete": c.post_complete,
        "pre": details_json(&c.pre),
        "post": details_json(&c.post),
    })
}

/// Local detail for one transcript (`id` = file stem, every boundary in it) or one boundary
/// (`id` = boundary uuid). Reads local files only and never opens the store.
pub fn compaction_details(projects_dir: &Path, id: &str) -> Result<Value, String> {
    let mut found = Vec::new();
    let (files, mut unreadable) = collect_files(projects_dir, false)?;
    for file in files {
        let by_stem = file.path.file_stem().and_then(|s| s.to_str()) == Some(id);
        let Ok(text) = fs::read(&file.path) else {
            unreadable += 1;
            continue;
        };
        if !by_stem && !String::from_utf8_lossy(&text).contains(id) {
            continue;
        }
        let parsed = parse_transcript_bytes(&text);
        let has_boundary = parsed.steps.iter().any(|s| matches!(s, Step::Boundary(_)));
        if !has_boundary {
            continue;
        }
        for c in compactions(&parsed.steps) {
            if by_stem || c.boundary.uuid == id {
                found.push(compaction_json(&file.path, &c));
            }
        }
    }
    if found.is_empty() {
        return Err(format!(
            "no compaction found for {id} ({unreadable} unreadable entries skipped)"
        ));
    }
    Ok(json!({"id": id, "compactions": found}))
}

// ---------------------------------------------------------------------------------------------
// record / report
// ---------------------------------------------------------------------------------------------

pub(crate) const DAY_MS: i64 = 86_400_000;

pub struct RecordInputs {
    pub projects_dir: PathBuf,
    pub marks_path: PathBuf,
    pub machine_id: String,
    pub host: String,
    /// The running binary's [`crate::BUILD_COMMIT`]; stored in `machine_builds` so the report
    /// can say which build each machine runs.
    pub cort_commit: String,
    pub now_ms: i64,
    /// Event upload for this run; `None` leaves events out (compaction only).
    pub events: Option<UploadInputs>,
    /// Local usage database to upload health observations from.
    pub health: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordOutcome {
    Uploaded,
    UploadFailed {
        kind: crate::collect::ErrorKind,
        error: String,
    },
}

/// Store writes precede local progress. A failed write leaves the old progress in place, so the
/// next run resends or rescans and the store's idempotent inserts absorb duplicates.
pub fn record(store: &mut dyn MeasureStore, input: &RecordInputs) -> Result<RecordOutcome, String> {
    Ok(record_with_scan(store, input)?.1)
}

/// [`record`], also handing back what the scan saw. The summary is local only: it is printed to
/// the caller (cron appends it to measure.log) and never stored or uploaded.
pub fn record_with_scan(
    store: &mut dyn MeasureStore,
    input: &RecordInputs,
) -> Result<(ScanSummary, RecordOutcome), String> {
    record_with_scan_until(store, input, || Ok(()))
}

/// [`record_with_scan`] with a checkpoint after the uploads.
///
/// `before_finish` runs once the local writes and both uploads are done. An error there returns
/// immediately; the collection worker uses it to stop a run that has spent its
/// wall-clock budget. The scan summary does not survive that error -- the caller only needs the
/// reason -- and nothing is lost by that: upload progress is saved locally after each remote page.
pub fn record_with_scan_until(
    store: &mut dyn MeasureStore,
    input: &RecordInputs,
    before_finish: impl FnOnce() -> Result<(), String>,
) -> Result<(ScanSummary, RecordOutcome), String> {
    let mut build_stamp_error = None;
    if input.now_ms >= crate::telemetry::MEASURE_START_MS {
        store.upsert_machine_host(&input.machine_id, &input.host, input.now_ms)?;
        build_stamp_error = store
            .upsert_machine_build(&input.machine_id, &input.cort_commit, input.now_ms)
            .err();
    }
    let progress_path = input.marks_path.with_file_name("measure-progress.json");
    let usage_db = input
        .events
        .as_ref()
        .map(|e| e.usage_db.as_path())
        .or(input.health.as_deref());
    let (mut progress, progress_label) =
        measure_progress::open(store, &progress_path, &input.machine_id, usage_db)?;
    let mut marks = Watermarks::load(&input.marks_path);
    let mut scan = scan_transcripts(
        store,
        &input.projects_dir,
        &mut marks,
        &input.machine_id,
        &mut progress,
        &progress_path,
    )?;
    scan.progress = Some(progress_label.into());
    scan.build_stamp_error = build_stamp_error;
    if progress.compactions_complete {
        progress.save(&progress_path)?;
        marks.save(&input.marks_path)?;
    }
    // Events are independent of compactions: a failure here is reported beside the scan
    // and never fails the record (see `upload_events`).
    if let Some(events) = &input.events {
        scan.events = Some(
            upload_events_with_progress(store, events, &mut progress, &progress_path).to_json(),
        );
    }
    if let Some(usage_db) = &input.health {
        scan.health = Some(
            upload_health_events_with_progress(
                store,
                usage_db,
                &input.machine_id,
                &mut progress,
                &progress_path,
            )
            .to_json(),
        );
    }
    let failure = [&scan.events, &scan.health].iter().find_map(|report| {
        report
            .as_ref()
            .filter(|r| r["status"] == "failed")
            .map(|r| r["error"].as_str().unwrap_or("upload failed").to_string())
    });
    if failure.is_none() {
        before_finish()?;
    }
    Ok((
        scan,
        match failure {
            Some(error) => RecordOutcome::UploadFailed {
                kind: crate::collect::classify_error(&error),
                error,
            },
            None => RecordOutcome::Uploaded,
        },
    ))
}

/// First non-empty of the kernel hostname, `/etc/hostname`, the `hostname` command, `$HOSTNAME`;
/// else `unknown`.
///
/// macOS has neither file, and zsh exports `$HOST`, not `$HOSTNAME`, so before the command step a
/// MacBook uploaded as host `unknown` (2026-12-07, its first measure run). The command answers
/// what `claudecat fleet` calls it (`MacBook-Pro.local`); Linux never gets that far.
pub fn host_name() -> String {
    let files = ["/proc/sys/kernel/hostname", "/etc/hostname"];
    for f in files {
        if let Ok(s) = fs::read_to_string(f) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    if let Ok(out) = std::process::Command::new("hostname")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() && !name.is_empty() {
            return name;
        }
    }
    match std::env::var("HOSTNAME") {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => "unknown".to_string(),
    }
}

// Howard Hinnant's civil-date algorithms, so no date crate is needed.
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `YYYY-Www` for the UTC ISO week containing `ms`.
pub fn iso_week(ms: i64) -> String {
    let days = ms.div_euclid(DAY_MS);
    let weekday = (days + 3).rem_euclid(7); // 0 = Monday; 1970-01-01 was a Thursday
    let thursday = days - weekday + 3;
    let (year, _, _) = civil_from_days(thursday);
    let week = (thursday - days_from_civil(year, 1, 1)) / 7 + 1;
    format!("{year}-W{week:02}")
}

/// `YYYY-MM-DD HH:MM UTC`.
pub fn format_utc(ms: i64) -> String {
    let days = ms.div_euclid(DAY_MS);
    let rem = ms.rem_euclid(DAY_MS) / 60_000;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rem / 60, rem % 60)
}

pub struct ReportInputs {
    pub days: i64,
    pub compaction_days: i64,
    pub now_ms: i64,
    /// Local collection snapshot supplied by the CLI; store-only callers may leave it absent.
    pub collection: Option<Value>,
}

const METRICS: [&str; 4] = [
    "rereads",
    "repeated_commands",
    "transcript_lookups",
    "corrections",
];

fn deltas(r: &CompactionRow) -> [i64; 4] {
    [
        r.post.rereads - r.pre.rereads,
        r.post.repeated_commands - r.pre.repeated_commands,
        r.post.transcript_lookups - r.pre.transcript_lookups,
        r.post.corrections - r.pre.corrections,
    ]
}

fn median(sorted: &[i64]) -> Option<f64> {
    let n = sorted.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(sorted[n / 2] as f64),
        _ => Some((sorted[n / 2 - 1] + sorted[n / 2]) as f64 / 2.0),
    }
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

fn host_section(host: &str, machine_ids: &[String], rows: &[&CompactionRow]) -> Value {
    let compared: Vec<[i64; 4]> = rows
        .iter()
        .filter(|r| r.pre.tool_calls > 0)
        .map(|r| deltas(r))
        .collect();
    let mut metrics = serde_json::Map::new();
    for (i, name) in METRICS.iter().enumerate() {
        let mut col: Vec<i64> = compared.iter().map(|d| d[i]).collect();
        col.sort_unstable();
        metrics.insert(
            (*name).to_string(),
            json!({"median": median(&col), "sum": col.iter().sum::<i64>()}),
        );
    }
    let mut weeks: BTreeMap<String, (i64, i64, [i64; 4])> = BTreeMap::new();
    for r in rows {
        let e = weeks.entry(iso_week(r.time_ms)).or_default();
        e.0 += 1;
        if r.pre.tool_calls > 0 {
            e.1 += 1;
            for (acc, d) in e.2.iter_mut().zip(deltas(r)) {
                *acc += d;
            }
        }
    }
    let weeks: Vec<Value> = weeks
        .into_iter()
        .map(|(week, (n, cmp, sums))| {
            json!({"week": week, "compactions": n, "compared": cmp,
                "rereads": sums[0], "repeated_commands": sums[1],
                "transcript_lookups": sums[2], "corrections": sums[3]})
        })
        .collect();
    json!({
        "host": host,
        "machine_ids": machine_ids,
        "compactions": rows.len(),
        "compared": compared.len(),
        "no_baseline": rows.len() - compared.len(),
        "metrics": metrics,
        "weeks": weeks,
    })
}

fn gate_host_section(host: &str, machine_ids: &[String], rows: &[&GateRow]) -> Value {
    let mut harnesses: BTreeMap<String, Vec<&GateRow>> = BTreeMap::new();
    for row in rows {
        harnesses
            .entry(row.harness.as_deref().unwrap_or("unknown").to_string())
            .or_default()
            .push(row);
    }
    let harnesses: Vec<Value> = harnesses
        .into_iter()
        .map(|(harness, rows)| {
            let mut tags: BTreeMap<String, usize> = BTreeMap::new();
            let mut times = Vec::new();
            for row in &rows {
                // Only a `fired` row without a tag was written by a binary that predates the
                // hand-off; a row that never read its payload keeps its own outcome, and an
                // unreadable summary says so.
                let tag = match (row.gate.as_deref(), row.hook.as_deref()) {
                    (Some(gate), _) => gate,
                    (None, None) => "unparsed",
                    (None, Some("fired")) => "untagged",
                    (None, Some(hook)) => hook,
                };
                *tags.entry(tag.to_string()).or_default() += 1;
                if let Some(ms) = row.gate_ms {
                    times.push(ms);
                }
            }
            times.sort_unstable();
            let rank = |p: usize| times.get((times.len() * p).div_ceil(100).saturating_sub(1));
            let handed_off: usize = ["allow", "deny", "timeout", "error", "spawn_failed"]
                .iter()
                .map(|tag| tags.get(*tag).copied().unwrap_or(0))
                .sum();
            json!({
                "harness": harness,
                "fires": rows.len(),
                "tags": tags,
                "handed_off": handed_off,
                "gate_ms": {"p50": rank(50), "p95": rank(95), "max": times.last()},
            })
        })
        .collect();
    json!({"host": host, "machine_ids": machine_ids, "harnesses": harnesses})
}

/// Nearest-rank p50/p95/max of `values`, which must be sorted; nulls when empty.
fn nearest_rank(values: &[i64]) -> Value {
    let rank = |p: usize| values.get((values.len() * p).div_ceil(100).saturating_sub(1));
    json!({"n": values.len(), "p50": rank(50), "p95": rank(95), "max": values.last()})
}

fn recall_host_section(host: &str, machine_ids: &[String], rows: &[&RecallRow]) -> Value {
    let mut harnesses: BTreeMap<String, Vec<&RecallRow>> = BTreeMap::new();
    for row in rows {
        harnesses
            .entry(row.harness.as_deref().unwrap_or("unknown").to_string())
            .or_default()
            .push(row);
    }
    let harnesses: Vec<Value> = harnesses
        .into_iter()
        .map(|(harness, rows)| {
            let mut outcomes: BTreeMap<String, usize> = BTreeMap::new();
            let mut stalls: BTreeMap<String, usize> = BTreeMap::new();
            let mut samples: [Vec<i64>; 4] = Default::default();
            for row in &rows {
                *outcomes
                    .entry(row.hook.as_deref().unwrap_or("unparsed").to_string())
                    .or_default() += 1;
                if let Some(phase) = &row.stall_phase {
                    *stalls.entry(phase.clone()).or_default() += 1;
                }
                // Rows written before the timings existed carry none; they never become zeros.
                for (ms, values) in row.net_ms.iter().zip(&mut samples) {
                    if let Some(ms) = ms {
                        values.push(*ms);
                    }
                }
            }
            let mut net = serde_json::Map::new();
            for (phase, values) in RECALL_PHASES.iter().zip(&mut samples) {
                if !values.is_empty() {
                    values.sort_unstable();
                    net.insert(format!("{phase}_ms"), nearest_rank(values));
                }
            }
            json!({
                "harness": harness,
                "runs": rows.len(),
                "outcomes": outcomes,
                "stall_phase": stalls,
                "net": net,
            })
        })
        .collect();
    json!({"host": host, "machine_ids": machine_ids, "harnesses": harnesses})
}

/// Host -> (machine ids, `cort question` rows, recall rows carrying question fields).
type QuestionsByHost<'a> =
    BTreeMap<String, (Vec<String>, Vec<&'a QuestionRow>, Vec<&'a RecallRow>)>;

fn questions_host_section(
    host: &str,
    machine_ids: &[String],
    cmd_rows: &[&QuestionRow],
    recall_rows: &[&RecallRow],
) -> Value {
    // Two populations under one harness key: the `cort question` rows keyed by the harness the
    // caller declared, and the recall rows that carried question fields keyed by their harness.
    let mut by_harness: BTreeMap<String, (Vec<&QuestionRow>, Vec<&RecallRow>)> = BTreeMap::new();
    for row in cmd_rows {
        by_harness
            .entry(row.harness.as_deref().unwrap_or("unknown").to_string())
            .or_default()
            .0
            .push(row);
    }
    for row in recall_rows {
        by_harness
            .entry(row.harness.as_deref().unwrap_or("unknown").to_string())
            .or_default()
            .1
            .push(row);
    }
    let harnesses: Vec<Value> = by_harness
        .into_iter()
        .map(|(harness, (cmds, recs))| {
            let mut commands: BTreeMap<String, usize> = BTreeMap::new();
            let mut add_outcomes: BTreeMap<String, usize> = BTreeMap::new();
            for row in &cmds {
                *commands
                    .entry(row.verb.as_deref().unwrap_or("unparsed").to_string())
                    .or_default() += 1;
                if row.verb.as_deref() == Some("add") {
                    // An `add` row with no outcome was written before the recording tagged it.
                    let tag = match (row.outcome.as_deref(), row.similar_count.unwrap_or(0)) {
                        (Some("added"), n) if n > 0 => "similar".to_string(),
                        (Some("added"), _) => "written".to_string(),
                        (Some("exists"), _) => "exists".to_string(),
                        (None, _) => "untagged".to_string(),
                        (Some(other), _) => other.to_string(),
                    };
                    *add_outcomes.entry(tag).or_default() += 1;
                }
            }
            json!({
                "harness": harness,
                "commands": commands,
                "add_outcomes": add_outcomes,
                "sessions": recs.len(),
                "sessions_with_open": recs.iter().filter(|r| r.questions_open.unwrap_or(0) > 0).count(),
                "questions_shown": recs.iter().filter_map(|r| r.questions_shown).sum::<i64>(),
                "questions_dropped": recs.iter().filter(|r| r.questions_dropped).count(),
            })
        })
        .collect();
    json!({"host": host, "machine_ids": machine_ids, "harnesses": harnesses})
}

/// 2c forgetting counters for one host, from usage rows only (spec §9/a14): hit writes summed
/// over recall rows, `use` writes by outcome, mark-wrong writes by outcome, and review runs
/// with their queue sizes summed (`candidates`/`components`/`use_rows_read` as each run
/// reported them). A verb row with no outcome was written before the outcome tag existed, or
/// the verb refused — the two read the same in usage.db, so they share an `untagged` count
/// rather than being guessed apart.
fn forgetting_host_section(host: &str, machine_ids: &[String], rows: &[&ForgettingRow]) -> Value {
    let sum = |pick: &dyn Fn(&ForgettingRow) -> Option<i64>| {
        rows.iter().filter_map(|r| pick(r)).sum::<i64>()
    };
    let count = |verb: &str, outcome: Option<&str>| {
        rows.iter()
            .filter(|r| {
                r.verb.as_deref() == Some(verb)
                    && match outcome {
                        Some(o) => r.outcome.as_deref() == Some(o),
                        None => {
                            r.outcome.as_deref() != Some("used")
                                && r.outcome.as_deref() != Some("marked_wrong")
                                && r.outcome.as_deref() != Some("unchanged")
                        }
                    }
            })
            .count()
    };
    json!({
        "host": host,
        "machine_ids": machine_ids,
        "hit_writes": sum(&|r| r.use_hits_written),
        "hit_failed": sum(&|r| r.use_hits_failed),
        "use_writes": count("use", Some("used")),
        "use_already": rows.iter().filter(|r| r.verb.as_deref() == Some("use") && r.already).count(),
        "use_untagged": count("use", None),
        "mark_wrong": count("mark-wrong", Some("marked_wrong")),
        "mark_wrong_unchanged": count("mark-wrong", Some("unchanged")),
        "mark_wrong_untagged": count("mark-wrong", None),
        "review_runs": rows.iter().filter(|r| r.verb.as_deref() == Some("review")).count(),
        "candidates": sum(&|r| r.candidates),
        "components": sum(&|r| r.components),
        "use_rows_read": sum(&|r| r.use_rows_read),
    })
}

/// One entry per known machine, by host then id: the commit its binary was last seen with, when
/// that commit was first seen (an upper bound on the upgrade, since it is the first `cort measure`
/// run after it), and the commit before it. A machine with hosts but no build row ran only
/// binaries older than the stamp, and its `commit` is `null` -- never a guess.
fn build_sections(host_of: &BTreeMap<String, String>, rows: &[MachineBuild]) -> Vec<Value> {
    let mut by_machine: BTreeMap<&str, Vec<&MachineBuild>> = host_of
        .keys()
        .map(|machine| (machine.as_str(), Vec::new()))
        .collect();
    for row in rows {
        by_machine
            .entry(row.machine_id.as_str())
            .or_default()
            .push(row);
    }
    let mut sections: Vec<Value> = by_machine
        .into_iter()
        .map(|(machine, mut builds)| {
            builds.sort_by_key(|b| std::cmp::Reverse((b.last_seen_ms, b.first_seen_ms)));
            let host = host_of
                .get(machine)
                .cloned()
                .unwrap_or_else(|| format!("machine {}", short(machine)));
            let current = builds.first();
            json!({
                "host": host,
                "machine_id": machine,
                "commit": current.map(|b| b.commit.clone()),
                "first_seen": current.map(|b| format_utc(b.first_seen_ms)),
                "last_seen": current.map(|b| format_utc(b.last_seen_ms)),
                "previous": builds.get(1).map(|b| b.commit.clone()),
            })
        })
        .collect();
    sections.sort_by(|a, b| {
        (a["host"].as_str(), a["machine_id"].as_str())
            .cmp(&(b["host"].as_str(), b["machine_id"].as_str()))
    });
    sections
}

/// Reads the measurement store as it stands.
pub fn report(store: &mut dyn MeasureStore, input: &ReportInputs) -> Result<Value, String> {
    let since = input.now_ms - input.compaction_days * DAY_MS;
    let rows = store.compactions_since(since)?;
    let hosts = store.machine_hosts()?;

    // machine_id -> hosts, most recently seen first; the first one names the machine.
    let mut by_machine: BTreeMap<String, Vec<(i64, String)>> = BTreeMap::new();
    for h in &hosts {
        by_machine
            .entry(h.machine_id.clone())
            .or_default()
            .push((h.last_seen_ms, h.host.clone()));
    }
    let mut warnings = Vec::new();
    let mut host_of: BTreeMap<String, String> = BTreeMap::new();
    for (machine, list) in by_machine.iter_mut() {
        list.sort_by(|a, b| b.cmp(a));
        host_of.insert(machine.clone(), list[0].1.clone());
        if list.len() >= 2 {
            let names: Vec<&str> = list.iter().map(|(_, h)| h.as_str()).collect();
            warnings.push(format!(
                "machine {machine} has {} hosts: {} (counted under {})",
                list.len(),
                names.join(", "),
                list[0].1
            ));
        }
    }
    // Every recorded (machine, host) pair counts here, not just each machine's latest host.
    let mut machines_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for h in &hosts {
        let ids = machines_of.entry(h.host.clone()).or_default();
        if !ids.contains(&h.machine_id) {
            ids.push(h.machine_id.clone());
        }
    }
    for ids in machines_of.values_mut() {
        ids.sort();
    }
    for (host, ids) in &machines_of {
        if ids.len() >= 2 {
            warnings.push(format!(
                "host {host} has {} machine ids: {} (counted together)",
                ids.len(),
                ids.join(", ")
            ));
        }
    }

    // Every recorded host gets a section, compactions or not: a quiet machine is not an absent one.
    let mut grouped: BTreeMap<String, (Vec<String>, Vec<&CompactionRow>)> = BTreeMap::new();
    for (machine, host) in &host_of {
        grouped
            .entry(host.clone())
            .or_default()
            .0
            .push(machine.clone());
    }
    for r in &rows {
        let host = host_of
            .get(&r.machine_id)
            .cloned()
            .unwrap_or_else(|| format!("machine {}", short(&r.machine_id)));
        let entry = grouped.entry(host).or_default();
        if !entry.0.contains(&r.machine_id) {
            entry.0.push(r.machine_id.clone());
        }
        entry.1.push(r);
    }
    let sections: Vec<Value> = grouped
        .iter()
        .map(|(host, (ids, rs))| {
            let mut ids = ids.clone();
            ids.sort();
            host_section(host, &ids, rs)
        })
        .collect();
    let gate_since = (input.now_ms - input.days * DAY_MS).max(crate::telemetry::MEASURE_START_MS);
    let gate_rows = store.gate_rows_since(gate_since)?;
    let mut gate_grouped: BTreeMap<String, (Vec<String>, Vec<&GateRow>)> = grouped
        .iter()
        .map(|(host, (ids, _))| (host.clone(), (ids.clone(), Vec::new())))
        .collect();
    for row in &gate_rows {
        let host = host_of
            .get(&row.machine_id)
            .cloned()
            .unwrap_or_else(|| format!("machine {}", short(&row.machine_id)));
        let entry = gate_grouped.entry(host).or_default();
        if !entry.0.contains(&row.machine_id) {
            entry.0.push(row.machine_id.clone());
        }
        entry.1.push(row);
    }
    let gate_sections: Vec<Value> = gate_grouped
        .iter()
        .map(|(host, (ids, rs))| {
            let mut ids = ids.clone();
            ids.sort();
            gate_host_section(host, &ids, rs)
        })
        .collect();
    let recall_rows = store.recall_rows_since(gate_since)?;
    let mut recall_grouped: BTreeMap<String, (Vec<String>, Vec<&RecallRow>)> = grouped
        .iter()
        .map(|(host, (ids, _))| (host.clone(), (ids.clone(), Vec::new())))
        .collect();
    for row in &recall_rows {
        let host = host_of
            .get(&row.machine_id)
            .cloned()
            .unwrap_or_else(|| format!("machine {}", short(&row.machine_id)));
        let entry = recall_grouped.entry(host).or_default();
        if !entry.0.contains(&row.machine_id) {
            entry.0.push(row.machine_id.clone());
        }
        entry.1.push(row);
    }
    let recall_sections: Vec<Value> = recall_grouped
        .iter()
        .map(|(host, (ids, rs))| {
            let mut ids = ids.clone();
            ids.sort();
            recall_host_section(host, &ids, rs)
        })
        .collect();
    let question_rows = store.question_rows_since(gate_since)?;
    let mut questions_grouped: QuestionsByHost = grouped
        .iter()
        .map(|(host, (ids, _))| (host.clone(), (ids.clone(), Vec::new(), Vec::new())))
        .collect();
    for row in &question_rows {
        let host = host_of
            .get(&row.machine_id)
            .cloned()
            .unwrap_or_else(|| format!("machine {}", short(&row.machine_id)));
        let entry = questions_grouped.entry(host).or_default();
        if !entry.0.contains(&row.machine_id) {
            entry.0.push(row.machine_id.clone());
        }
        entry.1.push(row);
    }
    // A recall row joins the questions section only when it carries question fields; one
    // written before them says nothing about questions and must not inflate the session count.
    let mut counted_recall = 0;
    for row in &recall_rows {
        if row.questions_open.is_none() && row.questions_shown.is_none() && !row.questions_dropped {
            continue;
        }
        counted_recall += 1;
        let host = host_of
            .get(&row.machine_id)
            .cloned()
            .unwrap_or_else(|| format!("machine {}", short(&row.machine_id)));
        let entry = questions_grouped.entry(host).or_default();
        if !entry.0.contains(&row.machine_id) {
            entry.0.push(row.machine_id.clone());
        }
        entry.2.push(row);
    }
    let questions_sections: Vec<Value> = questions_grouped
        .iter()
        .map(|(host, (ids, cmd_rows, recall_for_host))| {
            let mut ids = ids.clone();
            ids.sort();
            questions_host_section(host, &ids, cmd_rows, recall_for_host)
        })
        .collect();
    // The forgetting section (2c §9/a14): usage rows only, never a ledger read, so the
    // section costs what every other measure section costs.
    let forgetting_rows = store.forgetting_rows_since(gate_since)?;
    let mut forgetting_grouped: BTreeMap<String, (Vec<String>, Vec<&ForgettingRow>)> = grouped
        .iter()
        .map(|(host, (ids, _))| (host.clone(), (ids.clone(), Vec::new())))
        .collect();
    for row in &forgetting_rows {
        let host = host_of
            .get(&row.machine_id)
            .cloned()
            .unwrap_or_else(|| format!("machine {}", short(&row.machine_id)));
        let entry = forgetting_grouped.entry(host).or_default();
        if !entry.0.contains(&row.machine_id) {
            entry.0.push(row.machine_id.clone());
        }
        entry.1.push(row);
    }
    let forgetting_sections: Vec<Value> = forgetting_grouped
        .iter()
        .map(|(host, (ids, rs))| {
            let mut ids = ids.clone();
            ids.sort();
            forgetting_host_section(host, &ids, rs)
        })
        .collect();
    // A failed read (a database no v3 binary has written to yet has no table) leaves the rest of
    // the report standing and says so; it never reads as "no machine has a build".
    let builds = match store.machine_builds() {
        Ok(rows) => json!({"machines": build_sections(&host_of, &rows)}),
        Err(error) => json!({"unavailable": error}),
    };
    Ok(json!({
        "builds": builds,
        "collection": input.collection,
        "days": input.days,
        "compactions": {
            "days": input.compaction_days,
            "total": rows.len(),
            "hosts": sections,
        },
        "gate": {"days": input.days, "total": gate_rows.len(), "hosts": gate_sections},
        "recall": {"days": input.days, "total": recall_rows.len(), "hosts": recall_sections},
        // The questions total counts every row the section is built from: each `cort question`
        // command row, plus each recall row carrying question fields.
        "questions": {
            "days": input.days,
            "total": question_rows.len() + counted_recall,
            "hosts": questions_sections,
        },
        "forgetting": {
            "days": input.days,
            "total": forgetting_rows.len(),
            "hosts": forgetting_sections,
        },
        "warnings": warnings,
    }))
}

/// Two nonempty lines shared by `measure status -f lean` and the report's first section.
pub fn render_collection_status(value: &Value) -> String {
    let field = |lane: &Value, key: &str| {
        lane[key]
            .as_i64()
            .map(|n| n.to_string())
            .unwrap_or_else(|| "unknown".into())
    };
    // A person reads these two lines, so times are UTC, without the spaces `format_utc` puts in
    // (one token per field); the JSON keeps milliseconds.
    let when = |lane: &Value, key: &str| {
        lane[key].as_i64().map_or_else(
            || "never".to_string(),
            |ms| format_utc(ms).replacen(' ', "T", 1).replace(" UTC", "Z"),
        )
    };
    let batch = &value["batch"];
    let health = &value["health"];
    // Appended to a lane's line when its pending count is unknown, so `pending=unknown` always
    // says why.
    let why = |lane: &Value| {
        lane["pending_error"]
            .as_str()
            .map(|e| format!(" pending_error={e}"))
            .unwrap_or_default()
    };
    // A lane whose state file could not be read knows nothing but that.
    let broken = |name: &str, lane: &Value| {
        lane["state_error"]
            .as_str()
            .map(|e| format!("{name} pending=unknown state_error={e}\n"))
    };
    let failures = batch["failures"]
        .as_object()
        .map(|entries| {
            entries
                .iter()
                .map(|(harness, failure)| {
                    format!(
                        "{harness}:{}/{}",
                        failure["count"].as_u64().unwrap_or(0),
                        failure["last_error_kind"].as_str().unwrap_or("unknown")
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".into());
    let recent = health["unmapped_recent"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".into());
    let batch_line = broken("batch", batch).unwrap_or_else(|| {
        format!(
            "batch pending={} last_run={} last_ok={} upload_pending={} failures={failures}{}\n",
            field(batch, "pending"),
            when(batch, "last_run_ms"),
            when(batch, "last_ok_ms"),
            batch["upload_pending"].as_bool().unwrap_or(false),
            why(batch),
        )
    });
    let health_line = broken("health", health).unwrap_or_else(|| {
        format!(
            "health pending={} last_run={} unmapped_count={} unmapped_recent={recent}{}\n",
            field(health, "pending"),
            when(health, "last_run_ms"),
            field(health, "unmapped_count"),
            why(health),
        )
    });
    batch_line + &health_line
}

/// The `status` lean text: the collection lines, then local progress and the remote index check.
pub fn render_status(value: &Value) -> String {
    let mut out = render_collection_status(value);
    out.push_str(&format!(
        "progress={}\n",
        value["progress"].as_str().unwrap_or("unknown")
    ));
    match value["remote"]["missing_indexes"].as_array() {
        Some(missing) => {
            let names = missing
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",");
            out.push_str(&format!("remote missing_indexes={names}\n"));
        }
        None => out.push_str(&format!(
            "remote error={}\n",
            value["remote"]["error"].as_str().unwrap_or("unknown")
        )),
    }
    out
}

struct Paint(bool);

impl Paint {
    fn bold(&self, s: &str) -> String {
        if self.0 {
            format!("\x1b[1m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn yellow(&self, s: &str) -> String {
        if self.0 {
            format!("\x1b[33m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
}

/// One line per harness: run count, then every outcome and stalled phase by name; a second,
/// indented line carries the successful-read timings when any row has them.
fn render_recall(recall: &Value, p: &Paint, out: &mut String) {
    let count_list = |map: &Value| {
        map.as_object()
            .into_iter()
            .flatten()
            .map(|(k, n)| format!("{k} {}", n.as_u64().unwrap_or(0)))
            .collect::<Vec<_>>()
    };
    out.push('\n');
    out.push_str(&p.bold(&format!(
        "recall（最近 {} 天）",
        recall["days"].as_i64().unwrap_or(0)
    )));
    out.push('\n');
    let hosts = recall["hosts"].as_array().cloned().unwrap_or_default();
    if hosts.is_empty() {
        out.push_str("這段期間沒有 recall 列\n");
    }
    for host in &hosts {
        let ids: Vec<&str> = host["machine_ids"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        out.push('\n');
        out.push_str(&p.bold(&format!(
            "{}  ({})",
            host["host"].as_str().unwrap_or("?"),
            ids.join(", ")
        )));
        out.push('\n');
        let harnesses = host["harnesses"].as_array().cloned().unwrap_or_default();
        if harnesses.is_empty() {
            out.push_str("  這段期間沒有 recall 列\n");
        }
        for harness in harnesses {
            out.push_str(&format!(
                "  {}  runs {}",
                harness["harness"].as_str().unwrap_or("unknown"),
                harness["runs"].as_u64().unwrap_or(0),
            ));
            for item in count_list(&harness["outcomes"]) {
                out.push_str(&format!("  {item}"));
            }
            let stalls = count_list(&harness["stall_phase"]);
            if !stalls.is_empty() {
                out.push_str(&format!("  stall（{}）", stalls.join(" ")));
            }
            out.push('\n');
            let net: Vec<String> = RECALL_PHASES
                .iter()
                .filter_map(|phase| {
                    let t = harness["net"].get(format!("{phase}_ms"))?;
                    let n = |k: &str| t[k].as_i64().map_or("-".into(), |x| x.to_string());
                    Some(format!(
                        "{phase} p50 {} p95 {} max {}",
                        n("p50"),
                        n("p95"),
                        n("max")
                    ))
                })
                .collect();
            if !net.is_empty() {
                let n = RECALL_PHASES
                    .iter()
                    .filter_map(|phase| harness["net"][format!("{phase}_ms")]["n"].as_u64())
                    .max()
                    .unwrap_or(0);
                out.push_str(&format!("    net ms (n {n})  {}\n", net.join("  ")));
            }
        }
    }
}

/// One line per harness: the question verbs and add outcomes by count, then the session
/// questions when any recall row for the harness carried question fields. A segment prints
/// only when its count is nonzero; verbs and outcomes outside the fixed order follow sorted.
fn render_questions(questions: &Value, p: &Paint, out: &mut String) {
    let ordered = |map: &Value, fixed: &[&str]| -> Vec<String> {
        let empty = serde_json::Map::new();
        let entries = map.as_object().unwrap_or(&empty);
        let mut items: Vec<String> = fixed
            .iter()
            .filter_map(|key| {
                let n = entries.get(*key)?.as_u64().unwrap_or(0);
                (n > 0).then(|| format!("{key} {n}"))
            })
            .collect();
        let mut others: Vec<(&String, u64)> = entries
            .iter()
            .filter(|(k, _)| !fixed.contains(&k.as_str()))
            .map(|(k, v)| (k, v.as_u64().unwrap_or(0)))
            .filter(|(_, n)| *n > 0)
            .collect();
        others.sort();
        items.extend(others.into_iter().map(|(k, n)| format!("{k} {n}")));
        items
    };
    out.push('\n');
    out.push_str(&p.bold(&format!(
        "questions（最近 {} 天）",
        questions["days"].as_i64().unwrap_or(0)
    )));
    out.push('\n');
    let hosts = questions["hosts"].as_array().cloned().unwrap_or_default();
    if hosts.is_empty() {
        out.push_str("這段期間沒有 questions 列\n");
    }
    for host in &hosts {
        let ids: Vec<&str> = host["machine_ids"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        out.push('\n');
        out.push_str(&p.bold(&format!(
            "{}  ({})",
            host["host"].as_str().unwrap_or("?"),
            ids.join(", ")
        )));
        out.push('\n');
        let harnesses = host["harnesses"].as_array().cloned().unwrap_or_default();
        if harnesses.is_empty() {
            out.push_str("  這段期間沒有 questions 列\n");
        }
        for harness in harnesses {
            out.push_str(&format!(
                "  {}",
                harness["harness"].as_str().unwrap_or("unknown")
            ));
            for item in ordered(&harness["commands"], &["add", "list", "answer", "close"]) {
                out.push_str(&format!("  {item}"));
            }
            for item in ordered(
                &harness["add_outcomes"],
                &["written", "similar", "exists", "untagged"],
            ) {
                out.push_str(&format!("  {item}"));
            }
            let sessions = harness["sessions"].as_u64().unwrap_or(0);
            if sessions > 0 {
                out.push_str(&format!("  sessions {sessions}"));
                for key in ["sessions_with_open", "questions_shown", "questions_dropped"] {
                    let n = harness[key].as_u64().unwrap_or(0);
                    if n > 0 {
                        out.push_str(&format!("  {key} {n}"));
                    }
                }
            }
            out.push('\n');
        }
    }
}

/// One line per host: the 2c forgetting counters, each printed only when nonzero (the
/// questions section's rule), so a host with no use writes, mark-wrongs or reviews prints
/// its header and nothing else.
fn render_forgetting(forgetting: &Value, p: &Paint, out: &mut String) {
    out.push('\n');
    out.push_str(&p.bold(&format!(
        "forgetting（最近 {} 天）",
        forgetting["days"].as_i64().unwrap_or(0)
    )));
    out.push('\n');
    let hosts = forgetting["hosts"].as_array().cloned().unwrap_or_default();
    if hosts.is_empty() {
        out.push_str("這段期間沒有 forgetting 列\n");
    }
    for host in &hosts {
        let ids: Vec<&str> = host["machine_ids"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        out.push('\n');
        out.push_str(&p.bold(&format!(
            "{}  ({})",
            host["host"].as_str().unwrap_or("?"),
            ids.join(", ")
        )));
        out.push('\n');
        let mut line = String::new();
        for key in [
            "hit_writes",
            "hit_failed",
            "use_writes",
            "use_already",
            "use_untagged",
            "mark_wrong",
            "mark_wrong_unchanged",
            "mark_wrong_untagged",
            "review_runs",
            "candidates",
            "components",
            "use_rows_read",
        ] {
            let n = host[key].as_u64().unwrap_or(0);
            if n > 0 {
                line.push_str(&format!("  {key} {n}"));
            }
        }
        if line.is_empty() {
            out.push_str("  這段期間沒有 forgetting 列\n");
        } else {
            out.push_str(&line);
            out.push('\n');
        }
    }
}

fn render_builds(builds: &Value, p: &Paint, out: &mut String) {
    out.push('\n');
    out.push_str(&p.bold("版本（cort measure 上傳時所跑的 binary）"));
    out.push('\n');
    if let Some(why) = builds["unavailable"].as_str() {
        out.push_str(&format!("讀不到（{why}）\n"));
        return;
    }
    let machines = builds["machines"].as_array().cloned().unwrap_or_default();
    if machines.is_empty() {
        out.push_str("沒有任何機器\n");
    }
    for m in &machines {
        let id = m["machine_id"].as_str().unwrap_or("?");
        out.push_str(&format!(
            "  {}  ({})  ",
            m["host"].as_str().unwrap_or("?"),
            short(id)
        ));
        match m["commit"].as_str() {
            None => out.push_str("cort 未知（binary 早於 commit 戳記）"),
            Some(commit) => {
                out.push_str(&format!(
                    "cort {}  首見 {}  最近 {}",
                    crate::short_commit(commit),
                    m["first_seen"].as_str().unwrap_or("?"),
                    m["last_seen"].as_str().unwrap_or("?"),
                ));
                if let Some(previous) = m["previous"].as_str() {
                    out.push_str(&format!("  （之前 {}）", crate::short_commit(previous)));
                }
            }
        }
        out.push('\n');
    }
}

pub fn render_report(v: &Value, color: bool) -> String {
    let p = Paint(color);
    let mut out = String::new();
    if let Some(collection) = v.get("collection").filter(|v| !v.is_null()) {
        if let Some(why) = collection["unavailable"].as_str() {
            out.push_str(&format!("collection: unavailable ({why})\n"));
        } else if collection["no_local_state"] == true {
            out.push_str("collection: no local state\n");
        } else {
            out.push_str("collection:\n");
            out.push_str(&render_collection_status(collection));
        }
        out.push('\n');
    }
    let c = &v["compactions"];
    let days = c["days"].as_i64().unwrap_or(0);
    out.push_str(&p.bold(&format!("壓縮（最近 {days} 天）")));
    out.push('\n');
    let hosts = c["hosts"].as_array().cloned().unwrap_or_default();
    if hosts.is_empty() {
        out.push_str("這段期間沒有壓縮\n");
    }
    for h in &hosts {
        let ids: Vec<&str> = h["machine_ids"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        out.push('\n');
        out.push_str(&p.bold(&format!(
            "{}  ({})",
            h["host"].as_str().unwrap_or("?"),
            ids.join(", ")
        )));
        out.push('\n');
        if h["compactions"].as_i64().unwrap_or(0) == 0 {
            out.push_str("  這段期間沒有壓縮\n");
            continue;
        }
        out.push_str(&format!(
            "  壓縮 {} 次；可比較 {}，no baseline {}（前窗沒有工具呼叫，只列後窗、不拿來比）\n",
            h["compactions"], h["compared"], h["no_baseline"]
        ));
        out.push_str("  後窗減前窗            中位數    總和\n");
        for name in METRICS {
            let m = &h["metrics"][name];
            let med = m["median"]
                .as_f64()
                .map_or("-".to_string(), |x| format!("{x:+.1}"));
            out.push_str(&format!(
                "  {name:<20} {med:>8} {:>7}\n",
                format!("{:+}", m["sum"].as_i64().unwrap_or(0))
            ));
        }
        out.push_str("  每週（UTC ISO 週，總和）\n");
        for w in h["weeks"].as_array().cloned().unwrap_or_default() {
            let n = |k: &str| w[k].as_i64().unwrap_or(0);
            out.push_str(&format!(
                "  {}  壓縮 {:>3}  rereads {:+}  repeated {:+}  lookups {:+}  corrections {:+}\n",
                w["week"].as_str().unwrap_or("?"),
                n("compactions"),
                n("rereads"),
                n("repeated_commands"),
                n("transcript_lookups"),
                n("corrections"),
            ));
        }
    }
    let gate = &v["gate"];
    out.push('\n');
    out.push_str(&p.bold(&format!(
        "閘門（最近 {} 天）",
        gate["days"].as_i64().unwrap_or(0)
    )));
    out.push('\n');
    let gate_hosts = gate["hosts"].as_array().cloned().unwrap_or_default();
    if gate_hosts.is_empty() {
        out.push_str("這段期間沒有 hook 列\n");
    }
    for host in &gate_hosts {
        let ids: Vec<&str> = host["machine_ids"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        out.push('\n');
        out.push_str(&p.bold(&format!(
            "{}  ({})",
            host["host"].as_str().unwrap_or("?"),
            ids.join(", ")
        )));
        out.push('\n');
        let harnesses = host["harnesses"].as_array().cloned().unwrap_or_default();
        if harnesses.is_empty() {
            out.push_str("  這段期間沒有 hook 列\n");
        }
        for harness in harnesses {
            let tags = &harness["tags"];
            let count = |tag: &str| tags[tag].as_u64().unwrap_or(0);
            let mut handed_tags = Vec::new();
            for tag in ["allow", "deny"] {
                if count(tag) > 0 {
                    handed_tags.push(format!("{tag} {}", count(tag)));
                }
            }
            let ms = |name: &str| {
                harness["gate_ms"][name]
                    .as_i64()
                    .map_or("-".to_string(), |n| n.to_string())
            };
            out.push_str(&format!(
                "  {}  fires {}  handed_off {}",
                harness["harness"].as_str().unwrap_or("unknown"),
                harness["fires"].as_u64().unwrap_or(0),
                harness["handed_off"].as_u64().unwrap_or(0),
            ));
            if !handed_tags.is_empty() {
                out.push_str(&format!("（{}）", handed_tags.join(" ")));
            }
            for tag in ["timeout", "error", "spawn_failed"] {
                if count(tag) > 0 {
                    out.push_str(&format!("  {tag} {}", count(tag)));
                }
            }
            out.push_str(&format!(
                "  gate_ms p50 {} p95 {} max {}",
                ms("p50"),
                ms("p95"),
                ms("max"),
            ));
            for (tag, number) in tags.as_object().into_iter().flatten() {
                if !["allow", "deny", "timeout", "error", "spawn_failed"].contains(&tag.as_str())
                    && number.as_u64().unwrap_or(0) > 0
                {
                    out.push_str(&format!("  {tag} {}", number.as_u64().unwrap_or(0)));
                }
            }
            out.push('\n');
        }
    }
    render_recall(&v["recall"], &p, &mut out);
    render_questions(&v["questions"], &p, &mut out);
    render_forgetting(&v["forgetting"], &p, &mut out);
    render_builds(&v["builds"], &p, &mut out);
    for w in v["warnings"].as_array().cloned().unwrap_or_default() {
        out.push_str(&p.yellow(&format!("警告：{}", w.as_str().unwrap_or(""))));
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------------------------
// ilogpipe advisory grading (#22): the lean report text gains one grading line when an external
// `ilogpipe` on `PATH` judges the report's aggregate summary. Advisory only — every failure
// (absent, spawn error, timeout, exit != 0, unreadable JSON, unknown verdict) degrades to
// `None`, and the caller prints today's text unchanged. The input is built only from fields the
// report already prints (warning lines, counts, tallies, latencies, host/harness names), capped
// at [`ILOGPIPE_INPUT_CAP`] bytes; no claim body, note, prompt, transcript or raw row is read.
// `report()` and `--json` never call it. Hook classification and hook-gate logic are untouched.
// ---------------------------------------------------------------------------------------------

/// How much of the aggregate summary is sent to `ilogpipe`, at most.
pub const ILOGPIPE_INPUT_CAP: usize = 8192;
/// How much of `ilogpipe`'s stdout is kept; past it the answer counts as unreadable.
const ILOGPIPE_OUTPUT_CAP: usize = 64 * 1024;
/// A manual foreground command: 10 s by default and as the ceiling for the env override —
/// the same shape as the zonein board call's manual cap (`zonein::BOARD_MANUAL_CAP`).
pub const ILOGPIPE_DEFAULT_BOUND: Duration = Duration::from_secs(10);
pub const ILOGPIPE_MANUAL_CAP: Duration = Duration::from_secs(10);
const ILOGPIPE_POLL: Duration = Duration::from_millis(5);
const ILOGPIPE_END_GRACE: Duration = Duration::from_millis(500);
const ILOGPIPE_VERDICTS: [&str; 4] = ["OK", "RETRYABLE", "ATTENTION", "BLOCK"];

/// Resolve the configured `CORT_MEASURE_ILOGPIPE_TIMEOUT_MS` text; unset, invalid or zero keeps
/// the default, and no value exceeds the manual cap.
pub fn ilogpipe_timeout(configured: Option<&str>) -> Duration {
    configured
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(ILOGPIPE_DEFAULT_BOUND)
        .min(ILOGPIPE_MANUAL_CAP)
}

fn truncate_bytes(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let mut end = cap;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// The aggregate summary sent to `ilogpipe`: the report's warning lines plus the counts,
/// tallies and latencies the report already prints, one line per host/harness. Nothing else
/// in the report value is read, so nothing else can reach the endpoint.
pub fn ilogpipe_input(v: &Value) -> String {
    let counts = |map: &Value| {
        map.as_object()
            .into_iter()
            .flatten()
            .map(|(k, n)| format!("{k} {}", n.as_u64().unwrap_or(0)))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let num = |value: &Value| value.as_i64().map_or("-".to_string(), |n| n.to_string());
    let mut out = String::from("cort measure report summary\n");
    let warnings = v["warnings"].as_array().cloned().unwrap_or_default();
    if warnings.is_empty() {
        out.push_str("warnings: none\n");
    }
    for w in &warnings {
        out.push_str(&format!("警告：{}\n", w.as_str().unwrap_or("")));
    }
    let gate = &v["gate"];
    out.push_str(&format!(
        "gate days={} total={}\n",
        gate["days"].as_i64().unwrap_or(0),
        gate["total"].as_u64().unwrap_or(0)
    ));
    for host in gate["hosts"].as_array().cloned().unwrap_or_default() {
        for h in host["harnesses"].as_array().cloned().unwrap_or_default() {
            out.push_str(&format!(
                "  {} {} fires={} handed_off={} gate_ms p50={} p95={} max={} tags {}\n",
                host["host"].as_str().unwrap_or("?"),
                h["harness"].as_str().unwrap_or("unknown"),
                h["fires"].as_u64().unwrap_or(0),
                h["handed_off"].as_u64().unwrap_or(0),
                num(&h["gate_ms"]["p50"]),
                num(&h["gate_ms"]["p95"]),
                num(&h["gate_ms"]["max"]),
                counts(&h["tags"]),
            ));
        }
    }
    let recall = &v["recall"];
    out.push_str(&format!(
        "recall days={} total={}\n",
        recall["days"].as_i64().unwrap_or(0),
        recall["total"].as_u64().unwrap_or(0)
    ));
    for host in recall["hosts"].as_array().cloned().unwrap_or_default() {
        for h in host["harnesses"].as_array().cloned().unwrap_or_default() {
            out.push_str(&format!(
                "  {} {} runs={} outcomes {} stall {}\n",
                host["host"].as_str().unwrap_or("?"),
                h["harness"].as_str().unwrap_or("unknown"),
                h["runs"].as_u64().unwrap_or(0),
                counts(&h["outcomes"]),
                counts(&h["stall_phase"]),
            ));
            for phase in RECALL_PHASES {
                let t = &h["net"][format!("{phase}_ms")];
                if !t.is_null() {
                    out.push_str(&format!(
                        "    net {phase} n={} p50={} p95={} max={}\n",
                        t["n"].as_u64().unwrap_or(0),
                        num(&t["p50"]),
                        num(&t["p95"]),
                        num(&t["max"]),
                    ));
                }
            }
        }
    }
    let questions = &v["questions"];
    out.push_str(&format!(
        "questions days={} total={}\n",
        questions["days"].as_i64().unwrap_or(0),
        questions["total"].as_u64().unwrap_or(0)
    ));
    for host in questions["hosts"].as_array().cloned().unwrap_or_default() {
        for h in host["harnesses"].as_array().cloned().unwrap_or_default() {
            out.push_str(&format!(
                "  {} {} commands {} add_outcomes {} sessions={} sessions_with_open={} shown={} dropped={}\n",
                host["host"].as_str().unwrap_or("?"),
                h["harness"].as_str().unwrap_or("unknown"),
                counts(&h["commands"]),
                counts(&h["add_outcomes"]),
                h["sessions"].as_u64().unwrap_or(0),
                h["sessions_with_open"].as_u64().unwrap_or(0),
                h["questions_shown"].as_u64().unwrap_or(0),
                h["questions_dropped"].as_u64().unwrap_or(0),
            ));
        }
    }
    let compactions = &v["compactions"];
    out.push_str(&format!(
        "compactions days={} total={}\n",
        compactions["days"].as_i64().unwrap_or(0),
        compactions["total"].as_u64().unwrap_or(0)
    ));
    for host in compactions["hosts"].as_array().cloned().unwrap_or_default() {
        let metrics: Vec<String> = METRICS
            .iter()
            .map(|name| {
                format!(
                    "{name} sum={}",
                    host["metrics"][name]["sum"].as_i64().unwrap_or(0)
                )
            })
            .collect();
        out.push_str(&format!(
            "  {} compactions={} compared={} no_baseline={} {}\n",
            host["host"].as_str().unwrap_or("?"),
            host["compactions"].as_i64().unwrap_or(0),
            host["compared"].as_i64().unwrap_or(0),
            host["no_baseline"].as_i64().unwrap_or(0),
            metrics.join(" "),
        ));
    }
    truncate_bytes(&out, ILOGPIPE_INPUT_CAP)
}

/// One `ilogpipe: <VERDICT> ...` line from its one JSON object, or `None` when the answer is
/// not a verdict this report can quote. Free text is flattened to one line and capped.
fn ilogpipe_grading_line(stdout: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(stdout).ok()?;
    let verdict = value["verdict"].as_str()?;
    if !ILOGPIPE_VERDICTS.contains(&verdict) {
        return None;
    }
    let flat = |text: &str, cap: usize| {
        let one_line: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let collapsed = one_line.split_whitespace().collect::<Vec<_>>().join(" ");
        collapsed.chars().take(cap).collect::<String>()
    };
    let mut line = format!("ilogpipe: {verdict}");
    if let Some(confidence) = value["confidence"].as_f64() {
        line.push_str(&format!(" confidence={confidence:.2}"));
    }
    if value["truncated"].as_bool() == Some(true) {
        line.push_str(" truncated");
    }
    if let Some(model) = value["model"].as_str().filter(|m| !m.is_empty()) {
        line.push_str(&format!(" model={}", flat(model, 80)));
    }
    if let Some(reason) = value["reason"].as_str().filter(|r| !r.is_empty()) {
        line.push_str(&format!(" reason: {}", flat(reason, 200)));
    }
    Some(line)
}

/// Run one `ilogpipe` command built by the caller (the real `ilogpipe --json` from
/// [`grade_report_warnings`], a fake in tests) with `input` on stdin, under `bound`. The
/// whole process group is killed on the bound, and swept again when the leader exits:
/// `ilogpipe` may be a wrapper, and nothing it started may outlive the call. Every failure
/// is `None`.
pub fn run_ilogpipe_grade(mut command: Command, input: &str, bound: Duration) -> Option<String> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + bound;
    if let Some(mut stdin) = child.stdin.take() {
        let bytes = input.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let pipe = child.stdout.take();
    let (tx, rx) = mpsc::channel::<(Vec<u8>, bool)>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut kept: Vec<u8> = Vec::new();
        let mut overflowed = false;
        if let Some(mut pipe) = pipe {
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = ILOGPIPE_OUTPUT_CAP - kept.len();
                        kept.extend_from_slice(&buf[..n.min(room)]);
                        overflowed |= n > room;
                    }
                }
            }
        }
        let _ = tx.send((kept, overflowed));
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                #[cfg(unix)]
                crate::probe::kill_group(child.id());
                break Some(status);
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(ILOGPIPE_POLL),
            _ => {
                #[cfg(unix)]
                crate::probe::kill_group(child.id());
                #[cfg(not(unix))]
                let _ = child.kill();
                let reap_by = Instant::now() + ILOGPIPE_END_GRACE;
                while Instant::now() < reap_by && !matches!(child.try_wait(), Ok(Some(_))) {
                    std::thread::sleep(ILOGPIPE_POLL);
                }
                let _ = child.wait();
                break None;
            }
        }
    };
    let status = status?;
    if !status.success() {
        return None;
    }
    let (stdout, overflowed) = rx.recv_timeout(ILOGPIPE_END_GRACE).ok()?;
    if overflowed {
        return None;
    }
    ilogpipe_grading_line(&stdout)
}

/// The advisory grading line for one report value, or `None` — the caller then prints the
/// report exactly as it would without this. Resolves `ilogpipe` on `PATH` like every other
/// external tool here; absent from `PATH`, the feature simply never appears.
pub fn grade_report_warnings(v: &Value) -> Option<String> {
    let input = ilogpipe_input(v);
    if input.trim().is_empty() {
        return None;
    }
    let bound = ilogpipe_timeout(
        std::env::var("CORT_MEASURE_ILOGPIPE_TIMEOUT_MS")
            .ok()
            .as_deref(),
    );
    let mut command = Command::new("ilogpipe");
    command.arg("--json");
    run_ilogpipe_grade(command, &input, bound)
}
