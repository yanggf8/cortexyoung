//! Reviewed memory entries and source checks.
//! `memory_store` reads and writes the shared database.

use crate::memory_lifecycle::LifecycleEvent;
use crate::memory_stage::{self, Stage, Staging};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA: u32 = 1;
/// English function words left out of partial-match scoring (see `recall_ledger_inner`).
pub(crate) const PARTIAL_IGNORED: &[&str] = &[
    "a", "about", "an", "and", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from",
    "how", "in", "into", "is", "it", "of", "on", "or", "should", "that", "the", "this", "to",
    "was", "we", "what", "when", "where", "which", "who", "why", "with",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: String,
    pub key: String,
    pub claim: String,
    pub source: String,
    pub source_line: usize,
    pub source_sha256: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsourced: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_line_sha256: Option<String>,
    pub recorded_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolves: Vec<String>,
    /// The writer's `usage::machine_id`. Without it a reader cannot tell a claim another machine
    /// wrote from one its own machine wrote, so a cross-machine read is unverifiable from the data
    /// alone. Rows written before this field existed carry none and say nothing about their origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine_source: Option<String>,
    /// The project id that recorded or globalized this entry (#20). Present only on
    /// global entries: provenance for the reader, never a join the reader must satisfy.
    /// Absent on pre-feature rows and on every project-scope row, so their serialization
    /// is byte-identical to before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_project: Option<String>,
    /// The source entry's full id when this entry was lifted by `globalize` (#20 t2);
    /// absent for a directly-recorded global.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_entry: Option<String>,
    /// `YYYY-MM-DD` by which a result is expected (#29): a still-active entry past this
    /// date is a waiting memory whose result has not landed, marked display-only in
    /// recall. Absent on every pre-feature row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_until: Option<String>,
    /// The human's words when this entry records their correction (#52). Such an entry is
    /// `long_term` with no expiry and leads the session-start summary. A superseding entry does
    /// not inherit it. Absent on every other row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrected: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryLedger {
    pub schema: u32,
    pub entries: Vec<MemoryEntry>,
}

impl Default for MemoryLedger {
    fn default() -> Self {
        Self {
            schema: SCHEMA,
            entries: Vec::new(),
        }
    }
}

/// JSON presented to an agent; storage continues to serialize `MemoryEntry` directly.
pub fn entry_view(entry: &MemoryEntry) -> serde_json::Value {
    serde_json::Value::Object(entry_fields(entry))
}

fn entry_fields(entry: &MemoryEntry) -> serde_json::Map<String, serde_json::Value> {
    // A struct of strings and integers always serializes to an object; an empty map is the
    // never-taken fallback, so printing an entry can never panic.
    let mut fields = match serde_json::to_value(entry) {
        Ok(serde_json::Value::Object(fields)) => fields,
        _ => serde_json::Map::new(),
    };
    if entry.unsourced {
        fields.remove("source");
        fields.remove("source_line");
        fields.remove("source_sha256");
    }
    if let Ok(ns) = entry.recorded_at.parse::<i128>() {
        let seconds = ns.div_euclid(1_000_000_000);
        let days = seconds.div_euclid(86_400);
        // The requested four-digit UTC year has a finite representable range.
        if (-719_528..=2_932_896).contains(&days) {
            let (year, month, day) = crate::measure::civil_from_days(days as i64);
            let time = seconds.rem_euclid(86_400);
            fields.insert(
                "recorded_at_utc".into(),
                format!(
                    "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
                    time / 3600,
                    time % 3600 / 60,
                    time % 60
                )
                .into(),
            );
        }
    }
    fields
}

#[derive(Clone, Debug)]
pub struct MemoryHit {
    pub entry: MemoryEntry,
    pub matched_terms: Option<Vec<String>>,
    /// Evidence checks source bytes, not whether the claim follows from its context.
    pub evidence_status: String,
    pub source_file_changed: Option<bool>,
    /// `same_line`, `moved` (the cited line's exact text now sits only at `source_line_now`),
    /// `moved_ambiguous` (it sits at several lines), `changed` (it sits nowhere) or
    /// `source_missing`. Absent for rows recorded without a line hash.
    pub source_line_status: Option<String>,
    pub source_line_now: Option<usize>,
    /// The lifecycle state, set only on an enabled project and only when the entry is
    /// `rare` or hidden; other hits carry none.
    pub lifecycle: Option<String>,
    /// `"global"` on a hit merged from the global-lessons ledger (#20 §4.1); absent on every
    /// project hit, so a project-only answer serializes byte-identically to before the merge.
    pub scope: Option<String>,
    /// The merged global hit's origin project (the entry's `origin_project`), repeated at hit
    /// level per §4.1; absent on project hits and on a global entry carrying no origin.
    pub origin_project: Option<String>,
    /// The entry's `waiting_until` date (#29), set only when that date is before today:
    /// the hit is a waiting memory past its expected-result date. Serialized as
    /// `waiting_until` only in that case.
    pub waiting_until: Option<String>,
    /// The entry's stage (#52), `None` where nothing is staged. Not serialized: `lifecycle`
    /// says `rare` or the hidden state.
    pub stage: Option<Stage>,
    /// `rare` long enough that automatic archiving, were it built, would have hidden it.
    pub long_rare: bool,
    /// On a hidden hit, the event that hid it: its quote and successor are what `restore` is
    /// judged by.
    pub release: Option<Box<LifecycleEvent>>,
}

impl Serialize for MemoryHit {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = entry_fields(&self.entry);
        fields.insert(
            "evidence_status".into(),
            self.evidence_status.clone().into(),
        );
        if let Some(changed) = self.source_file_changed {
            fields.insert("source_file_changed".into(), changed.into());
        }
        if let Some(status) = &self.source_line_status {
            fields.insert("source_line_status".into(), status.clone().into());
        }
        if let Some(line) = self.source_line_now {
            fields.insert("source_line_now".into(), line.into());
        }
        if let Some(terms) = &self.matched_terms {
            fields.insert("matched_terms".into(), terms.clone().into());
        }
        if let Some(state) = &self.lifecycle {
            fields.insert("lifecycle".into(), state.clone().into());
        }
        if let Some(scope) = &self.scope {
            fields.insert("scope".into(), scope.clone().into());
        }
        if let Some(origin) = &self.origin_project {
            fields.insert("origin_project".into(), origin.clone().into());
        }
        // #29: `waiting_until` rides a hit only when the wait expired; the entry's own
        // field (which storage/entry_view carry) is stripped here otherwise.
        fields.remove("waiting_until");
        if let Some(waiting) = &self.waiting_until {
            fields.insert("waiting_until".into(), waiting.clone().into());
        }
        // What hid a hidden hit, under --all.
        if let Some(release) = &self.release {
            for (field, value) in [
                ("quote", &release.quote),
                ("superseded_by", &release.superseded_by),
                ("note", &release.note),
            ] {
                if let Some(value) = value {
                    fields.insert(field.into(), value.clone().into());
                }
            }
        }
        fields.serialize(serializer)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct MemoryRecall {
    /// An absent ledger is different from a present ledger with no matching entries.
    pub ledger_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_status: Option<String>,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub match_kind: Option<String>,
    pub hits: Vec<MemoryHit>,
    /// Lifecycle rows that could not be read (set only when more than zero).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle_unreadable: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle_hint: Option<String>,
    /// The global selection's own match kind (`all` or `partial`, #20 §4.1), computed inside
    /// the global selection; absent when the global selection is empty. `match` above keeps
    /// describing the project selection exactly as before the merge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_match_kind: Option<String>,
    /// Full-term global matches the 5-per-query cap left out (set only when more than zero).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_omitted: Option<usize>,
    #[serde(skip)]
    pub staging_read: StagingRead,
}

/// Whether an answer's entries were staged (#52), for the usage row: a count over a scope that
/// should have been staged and was not is not a count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StagingRead {
    /// Nothing to stage: lifecycle off, or a path that never stages.
    #[default]
    Off,
    Done,
    /// The use trail could not be read or decoded: everything is shown unstaged.
    Failed,
}

pub(crate) const LIFECYCLE_UNREADABLE_HINT: &str = "some lifecycle rows could not be read; cort memory list shows what was applied, cort memory recall --all finds anything hidden";

/// Whether a ledger holds every row of the component (`Whole`) or only a returned subset, in which
/// a predecessor may legitimately be absent (`Subset`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Whole,
    Subset,
}

/// The `YYYY-MM-DD` shape `waiting_until` accepts (#29): ten characters, digits and
/// dashes at 4/7, a plausible month (01-12) and day (01-31).
pub(crate) fn valid_waiting_until(raw: &str) -> bool {
    let b = raw.as_bytes();
    if b.len() != 10 || b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return false;
    }
    if !b
        .iter()
        .enumerate()
        .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return false;
    }
    let month: u32 = raw[5..7].parse().unwrap_or(0);
    let day: u32 = raw[8..10].parse().unwrap_or(0);
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

/// UTC `YYYY-MM-DD` of a nanosecond epoch reading, for the waiting-expiry comparison
/// (`waiting_until` compares lexicographically against it).
pub(crate) fn utc_date(now_ns: i128) -> String {
    let days = now_ns.div_euclid(86_400_000_000_000);
    let (year, month, day) = crate::measure::civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Current epoch nanoseconds; 0 only if the clock precedes the epoch (never in practice).
pub(crate) fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// The expired `waiting_until` of an entry at `now_ns` (#29): set and before today (UTC).
pub(crate) fn expired_waiting_until(entry: &MemoryEntry, now_ns: i128) -> Option<String> {
    entry
        .waiting_until
        .as_ref()
        .filter(|until| until.as_str() < utc_date(now_ns).as_str())
        .cloned()
}

pub(crate) fn validate(ledger: &MemoryLedger, scope: Scope) -> Result<(), String> {
    if ledger.schema != SCHEMA {
        return Err(format!("unsupported memory schema {}", ledger.schema));
    }
    let mut ids = HashSet::new();
    let by_id: HashMap<_, _> = ledger.entries.iter().map(|e| (e.id.as_str(), e)).collect();
    for entry in &ledger.entries {
        if entry.id.is_empty() || !ids.insert(entry.id.as_str()) {
            return Err(format!("empty or duplicate memory id: {}", entry.id));
        }
        if entry.key.trim().is_empty() || entry.claim.trim().is_empty() {
            return Err(format!("empty key or claim in memory {}", entry.id));
        }
        if entry
            .origin_project
            .as_deref()
            .is_some_and(|origin| origin.trim().is_empty())
            || entry
                .origin_entry
                .as_deref()
                .is_some_and(|origin| origin.trim().is_empty())
        {
            return Err(format!("empty origin in memory {}", entry.id));
        }
        if entry
            .waiting_until
            .as_deref()
            .is_some_and(|until| !valid_waiting_until(until))
        {
            return Err(format!("invalid waiting_until in memory {}", entry.id));
        }
        if entry.source_line == 0 || !safe_relative(Path::new(&entry.source)) {
            return Err(format!("invalid source in memory {}", entry.id));
        }
        if (!entry.resolves.is_empty() && entry.resolves.len() < 2)
            || (entry.supersedes.is_some() && !entry.resolves.is_empty())
        {
            return Err(format!("invalid resolution in memory {}", entry.id));
        }
        let predecessors = entry.supersedes.iter().chain(entry.resolves.iter());
        let mut unique = HashSet::new();
        for old in predecessors {
            if !unique.insert(old) {
                return Err(format!("memory {} repeats a superseded id", entry.id));
            }
            let Some(prior) = by_id.get(old.as_str()) else {
                if scope == Scope::Subset {
                    continue;
                }
                return Err(format!("memory {} supersedes missing id {old}", entry.id));
            };
            // Supersession is append-only: referring to a later record would allow cycles and
            // could silently leave a key with no active answer after a hand-edited Git merge.
            if prior.key != entry.key || old == &entry.id || !ids.contains(old.as_str()) {
                return Err(format!("memory {} has invalid supersession", entry.id));
            }
        }
    }
    Ok(())
}

fn safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

pub(crate) fn source_root(root: &Path) -> PathBuf {
    Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(root)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|path| PathBuf::from(path.trim_end_matches(['\n', '\r'])))
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| root.to_path_buf())
}

pub(crate) fn record_source(root: &Path, source: &Path) -> Result<(PathBuf, PathBuf), String> {
    let error = "source must be a relative path inside the repository";
    if source.is_absolute() || source.as_os_str().is_empty() {
        return Err(error.into());
    }
    let top = fs::canonicalize(source_root(root))
        .map_err(|e| format!("cannot open project root: {e}"))?;
    // Resolve through the filesystem, not lexically: `link/../x` follows `link` first, exactly
    // as reading the file will, so the path stored is the file that gets hashed.
    let base = fs::canonicalize(root).map_err(|e| format!("cannot open project root: {e}"))?;
    // Relative to the invoking directory first, as git reads a path; when nothing is there, relative
    // to the top level, because that is how recall prints every source and an agent copies it back.
    // Only when nothing at all is there: a dangling symlink or an unreadable entry at the invoking
    // path is the caller's file and its error is theirs, never a reason to cite a different file.
    let here = base.join(source);
    let nothing_here = nothing_at(&base, source);
    let candidate = if nothing_here { top.join(source) } else { here };
    let real = fs::canonicalize(&candidate).map_err(|e| {
        if nothing_here {
            format!(
                "cannot open source {} (not in the current directory or at the repository top level): {e}",
                source.display()
            )
        } else {
            format!("cannot open source {}: {e}", source.display())
        }
    })?;
    let relative = real
        .strip_prefix(&top)
        .map_err(|_| error.to_string())?
        .to_path_buf();
    if !safe_relative(&relative) {
        return Err(error.into());
    }
    Ok((top, relative))
}

/// True only when walking `relative` from `base` reaches a component that does not exist, with
/// every component before it present and resolvable. A dangling symlink anywhere on the way, or any
/// error other than not-found, means something is there that the caller named.
fn nothing_at(base: &Path, relative: &Path) -> bool {
    let mut path = base.to_path_buf();
    for component in relative.components() {
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() && fs::metadata(&path).is_err() => {
                return false
            }
            Ok(_) => {}
            Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
        }
    }
    false
}

fn source_bytes(root: &Path, relative: &Path) -> Result<Vec<u8>, String> {
    if !safe_relative(relative) {
        return Err("source must be a relative path inside the repository".into());
    }
    let real_root = fs::canonicalize(root).map_err(|e| format!("cannot open project root: {e}"))?;
    let real_source = fs::canonicalize(real_root.join(relative))
        .map_err(|e| format!("cannot open source {}: {e}", relative.display()))?;
    if !real_source.starts_with(&real_root) || !real_source.is_file() {
        return Err("source resolves outside the repository or is not a file".into());
    }
    fs::read(&real_source).map_err(|e| format!("cannot read source {}: {e}", relative.display()))
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn line_hash(bytes: &[u8], line: usize) -> Option<String> {
    std::str::from_utf8(bytes)
        .ok()?
        .lines()
        .nth(line.checked_sub(1)?)
        .map(|text| hash(text.as_bytes()))
}

/// Where the cited line's exact text sits now. This locates the line; it does not vouch for the
/// claim. A line can keep its text and move into a section that reverses its meaning ("Current"
/// to "Deprecated"), so `moved` tells the reader where to look, and the reader still judges the
/// surrounding context before treating the claim as supported.
fn locate_line(bytes: &[u8], line: usize, expected: &str) -> (&'static str, Option<usize>) {
    if line_hash(bytes, line).as_deref() == Some(expected) {
        return ("same_line", None);
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return ("changed", None);
    };
    let found: Vec<usize> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| hash(l.as_bytes()) == expected)
        .map(|(i, _)| i + 1)
        .collect();
    match found.as_slice() {
        [] => ("changed", None),
        [only] => ("moved", Some(*only)),
        _ => ("moved_ambiguous", None),
    }
}

pub(crate) fn active_entries(ledger: &MemoryLedger) -> Vec<&MemoryEntry> {
    let replaced: HashSet<_> = ledger
        .entries
        .iter()
        .flat_map(|entry| {
            entry
                .supersedes
                .iter()
                .chain(entry.resolves.iter())
                .map(String::as_str)
        })
        .collect();
    ledger
        .entries
        .iter()
        .filter(|entry| !replaced.contains(entry.id.as_str()))
        .collect()
}

/// Recall with no lifecycle: today's behaviour, the baseline `recall_ledger_view` must equal.
#[cfg(test)]
pub(crate) fn recall_ledger(
    root: &Path,
    query: &str,
    ledger: &MemoryLedger,
    present: bool,
    sync_status: Option<String>,
) -> MemoryRecall {
    recall_ledger_view(root, query, ledger, present, sync_status, None, false, None)
}

/// `recall_ledger` under a lifecycle fold. `None`, or a view of a disabled project, is exactly
/// `recall_ledger`; on an enabled project hidden entries are removed before term selection
/// unless `include_hidden`. `conflicts` names the keys holding two or more active entries; `None`
/// counts them over `ledger` itself, which must then be the whole ledger (a subset read passes
/// the set the database computed over every row).
#[allow(clippy::too_many_arguments)]
pub(crate) fn recall_ledger_view(
    root: &Path,
    query: &str,
    ledger: &MemoryLedger,
    present: bool,
    sync_status: Option<String>,
    view: Option<&crate::memory_lifecycle::LifecycleView>,
    include_hidden: bool,
    conflicts: Option<&BTreeSet<String>>,
) -> MemoryRecall {
    recall_ledger_view_in(
        root,
        query,
        ledger,
        present,
        sync_status,
        view,
        include_hidden,
        conflicts,
        Haystack::KeyClaim,
    )
}

/// `recall_ledger_view` over a chosen haystack; `Key` is layer 1 (`cort memory recall --keys`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn recall_ledger_view_in(
    root: &Path,
    query: &str,
    ledger: &MemoryLedger,
    present: bool,
    sync_status: Option<String>,
    view: Option<&crate::memory_lifecycle::LifecycleView>,
    include_hidden: bool,
    conflicts: Option<&BTreeSet<String>>,
    haystack: Haystack,
) -> MemoryRecall {
    recall_ledger_view_staged(
        root,
        query,
        ledger,
        present,
        sync_status,
        view,
        include_hidden,
        conflicts,
        haystack,
        None,
        now_ns(),
    )
}

/// `recall_ledger_view_in` with the stages explicit layer-2 recall orders and labels by (#52):
/// wake and layer 1 pass `None`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn recall_ledger_view_staged(
    root: &Path,
    query: &str,
    ledger: &MemoryLedger,
    present: bool,
    sync_status: Option<String>,
    view: Option<&crate::memory_lifecycle::LifecycleView>,
    include_hidden: bool,
    conflicts: Option<&BTreeSet<String>>,
    haystack: Haystack,
    staging: Option<&Staging>,
    now_ns: i128,
) -> MemoryRecall {
    recall_ledger_inner(
        &source_root(root),
        query,
        ledger,
        present,
        sync_status,
        None,
        view,
        include_hidden,
        conflicts,
        haystack,
        staging,
        false,
        now_ns,
        None,
    )
    .0
}

/// SessionStart evaluates evidence only for entries it can display. `top` is the work-tree top
/// level, resolved by the caller before its network wait so no subprocess runs after it.
/// Under an enabled lifecycle view hidden entries are removed before the sort and the cut and
/// do not count as omitted; `None` or a disabled view is the unstaged behaviour.
///
/// With `staging`, the human corrections `admit` takes lead, before the cut; under
/// `exclude_rare`, `rare` entries leave the shown pool before the 20-entry cut, not counted as
/// omitted. They stay in the ledger and in explicit recall. `exclude_rare: false` is the same cut
/// with them in, for the measure.
pub(crate) fn recall_ledger_for_hook(
    top: &Path,
    ledger: &MemoryLedger,
    view: Option<&crate::memory_lifecycle::LifecycleView>,
    staging: Option<&Staging>,
    exclude_rare: bool,
    admit: Admit<'_>,
) -> (MemoryRecall, usize) {
    recall_ledger_inner(
        top,
        "",
        ledger,
        !ledger.entries.is_empty(),
        Some("shared_database".into()),
        Some(20),
        view,
        false,
        None,
        Haystack::KeyClaim,
        staging,
        exclude_rare,
        now_ns(),
        Some(admit),
    )
}

/// The text recall matches terms against: key and claim (recall), or the key alone (layer 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Haystack {
    KeyClaim,
    Key,
}

impl Haystack {
    pub fn text(self, entry: &MemoryEntry) -> String {
        match self {
            Haystack::KeyClaim => format!("{} {}", entry.key, entry.claim).to_lowercase(),
            Haystack::Key => entry.key.to_lowercase().replace('-', ""),
        }
    }

    /// The query's terms as this haystack is searched: split on whitespace, lowercased. A key is
    /// searched without its hyphens, so `AP-107` and `ap107` find each other's keys; a term of
    /// hyphens alone then says nothing and is dropped, unless the query holds nothing else.
    pub fn terms(self, query: &str) -> Vec<String> {
        let terms: Vec<String> = query.split_whitespace().map(|s| s.to_lowercase()).collect();
        if self == Haystack::KeyClaim {
            return terms;
        }
        let bare: Vec<String> = terms
            .iter()
            .map(|t| t.replace('-', ""))
            .filter(|t| !t.is_empty())
            .collect();
        if bare.is_empty() {
            terms
        } else {
            bare
        }
    }
}

/// Terms the partial fallback scores: distinct, in first-occurrence order, without common words
/// or lone ASCII characters; a single CJK character is a word and is kept. Shared with the SQL
/// stage 2 (`memory_search::query_terms`), so both count the same terms.
pub(crate) fn partial_terms(terms: &[String]) -> Vec<String> {
    let mut distinct = Vec::new();
    for term in terms {
        let noise =
            PARTIAL_IGNORED.contains(&term.as_str()) || (term.len() == 1 && term.is_ascii());
        if !noise && !distinct.contains(term) {
            distinct.push(term.clone());
        }
    }
    distinct
}

/// Whether a partial match counts `term` as held: an ASCII term must start a word, any other term
/// may stand anywhere.
fn partial_term_in(haystack: &str, term: &str) -> bool {
    if term.is_ascii() {
        haystack
            .match_indices(term)
            .any(|(start, _)| start == 0 || !haystack.as_bytes()[start - 1].is_ascii_alphanumeric())
    } else {
        haystack.contains(term)
    }
}

/// Why a content recall found nothing: what an empty answer says beside `no hits`.
#[derive(Debug, Serialize)]
pub struct RecallMiss {
    /// Query words that stand in no entry searched, in query order.
    pub absent_terms: Vec<String>,
    /// The entries holding the most words of one query, under the half a partial hit needs.
    pub nearest: Vec<NearMiss>,
}

#[derive(Debug, Serialize)]
pub struct NearMiss {
    pub id: String,
    pub key: String,
    pub matched_terms: Vec<String>,
    /// How many words the query had, ignored ones left out.
    pub of: usize,
}

const NEAREST: usize = 3;

/// The miss of `queries` over a whole ledger, with the hidden cut recall makes.
pub(crate) fn recall_miss(
    queries: &[String],
    ledger: &MemoryLedger,
    view: &crate::memory_lifecycle::LifecycleView,
    include_hidden: bool,
) -> RecallMiss {
    let mut active = active_entries(ledger);
    if !include_hidden {
        active.retain(|entry| !view.state_of(&entry.id).is_some_and(|s| s.is_hidden()));
    }
    let pool: Vec<(&MemoryEntry, String)> = active
        .into_iter()
        .map(|entry| (entry, Haystack::KeyClaim.text(entry)))
        .collect();
    let mut absent_terms: Vec<String> = Vec::new();
    let mut near: Vec<(&MemoryEntry, Vec<String>, usize)> = Vec::new();
    for query in queries {
        let terms: Vec<String> = query.split_whitespace().map(|s| s.to_lowercase()).collect();
        let distinct = partial_terms(&terms);
        for term in &distinct {
            if !absent_terms.contains(term) && !pool.iter().any(|(_, text)| text.contains(term)) {
                absent_terms.push(term.clone());
            }
        }
        for (entry, text) in &pool {
            let matched: Vec<String> = distinct
                .iter()
                .filter(|term| partial_term_in(text, term))
                .cloned()
                .collect();
            if !matched.is_empty() {
                near.push((entry, matched, distinct.len()));
            }
        }
    }
    near.sort_by(|(a, a_terms, _), (b, b_terms, _)| {
        b_terms
            .len()
            .cmp(&a_terms.len())
            .then(b.recorded_at.cmp(&a.recorded_at))
            .then(a.id.cmp(&b.id))
    });
    let mut nearest: Vec<NearMiss> = Vec::new();
    for (entry, matched_terms, of) in near {
        if nearest.len() == NEAREST {
            break;
        }
        // Two queries may both come near one entry; its better match came first.
        if !nearest.iter().any(|n| n.id == entry.id) {
            nearest.push(NearMiss {
                id: entry.id.clone(),
                key: entry.key.clone(),
                matched_terms,
                of,
            });
        }
    }
    RecallMiss {
        absent_terms,
        nearest,
    }
}

type Selected<'a> = Vec<(&'a MemoryEntry, Option<Vec<String>>)>;

/// Which human corrections go ahead of date order at session start: asked newest first, at most
/// `lines` of them printing at most `bytes`, and none after the first that does not fit. A newest
/// one longer than `bytes` is admitted alone, to be printed cut.
pub(crate) struct CorrectionPriority {
    lines: usize,
    bytes: usize,
    admitted: usize,
    closed: bool,
}

impl CorrectionPriority {
    pub(crate) fn new(lines: usize, bytes: usize) -> Self {
        Self {
            lines,
            bytes,
            admitted: 0,
            closed: false,
        }
    }

    /// Whether the next correction, printing `len` bytes, goes ahead.
    pub(crate) fn admit(&mut self, len: usize) -> bool {
        if self.closed || self.admitted == self.lines {
            return false;
        }
        if len <= self.bytes {
            self.bytes -= len;
            self.admitted += 1;
            return true;
        }
        self.closed = true;
        self.admitted == 0
    }
}

/// Says of each correction, asked newest first, whether it goes ahead of date order.
pub(crate) type Admit<'a> = &'a mut dyn FnMut(&MemoryHit) -> bool;

/// `rare` last, then `long_term` first (`memory_stage::rank`); equal when nothing is staged.
fn stage_cmp(staging: Option<&Staging>, a: &MemoryEntry, b: &MemoryEntry) -> std::cmp::Ordering {
    let rank = |entry: &MemoryEntry| memory_stage::rank(staging.and_then(|s| s.get(&entry.id)));
    rank(a).cmp(&rank(b))
}

/// Order of entries that hold every term: stage, then the newest first, since the later record is
/// the likelier to be current. A key scan is a listing and stays in key order.
fn full_match_cmp(
    haystack: Haystack,
    staging: Option<&Staging>,
    a: &MemoryEntry,
    b: &MemoryEntry,
) -> std::cmp::Ordering {
    let tie = match haystack {
        Haystack::Key => a.key.cmp(&b.key),
        Haystack::KeyClaim => b.recorded_at.cmp(&a.recorded_at),
    };
    stage_cmp(staging, a, b).then(tie).then(a.id.cmp(&b.id))
}

/// The term-matching decision of a recall: every entry holding all terms, else (when
/// `allow_partial`, at least two terms) the partial fallback. Returns the selection and whether
/// the partial rule applied. Shared by `recall_ledger_inner` and `recall_selection`.
///
/// A selection is single-tier -- partial runs only when no entry matched every term -- so a stage
/// never promotes a partial hit above a full one. Within partials the key is matched-terms count
/// desc, then the stage (`rare` last, `long_term` first), then recorded_at desc, id asc; the
/// 5-cap truncates after this ordering. Full-term ordering lives in the callers (stage, then
/// key/id).
fn select_terms<'a>(
    terms: &[String],
    active: &[&'a MemoryEntry],
    allow_partial: bool,
    hay: Haystack,
    staging: Option<&Staging>,
) -> (Selected<'a>, bool) {
    let mut selected: Selected<'a> = active
        .iter()
        .filter(|entry| {
            let haystack = hay.text(entry);
            terms.iter().all(|term| haystack.contains(term))
        })
        .map(|entry| (*entry, None))
        .collect();
    // Partial scoring: ASCII terms must start a word, while non-ASCII terms keep substring
    // matching. The all-terms match above is unchanged.
    let distinct = partial_terms(terms);
    let partial = selected.is_empty() && terms.len() >= 2 && allow_partial;
    if partial && !distinct.is_empty() {
        selected = active
            .iter()
            .filter_map(|entry| {
                let haystack = hay.text(entry);
                let matched: Vec<_> = distinct
                    .iter()
                    .filter(|term| partial_term_in(&haystack, term))
                    .cloned()
                    .collect();
                (matched.len() * 2 >= distinct.len()).then_some((*entry, Some(matched)))
            })
            .collect();
        selected.sort_by(|(a, a_terms), (b, b_terms)| {
            let count = |t: &Option<Vec<String>>| t.as_ref().map_or(0, Vec::len);
            count(b_terms)
                .cmp(&count(a_terms))
                .then_with(|| stage_cmp(staging, a, b))
                .then(b.recorded_at.cmp(&a.recorded_at))
                .then(a.id.cmp(&b.id))
        });
        selected.truncate(5);
    }
    (selected, partial)
}

/// The ids a recall of `query` would match among `active` entries, in recall's output order, and
/// whether the match was partial. For replaying recorded queries against a ledger snapshot.
///
/// `active` must already be the active entries only: unlike `recall_ledger`, nothing here filters
/// out superseded or resolved entries, so the caller does (a `cort memory list` snapshot already
/// has).
pub fn recall_selection(query: &str, active: &[MemoryEntry]) -> (Vec<String>, bool) {
    recall_selection_in(query, active, Haystack::KeyClaim)
}

/// `recall_selection` over a chosen haystack.
pub fn recall_selection_in(
    query: &str,
    active: &[MemoryEntry],
    haystack: Haystack,
) -> (Vec<String>, bool) {
    recall_selection_staged(query, active, haystack, None)
}

/// `recall_selection_in` under the stage ordering explicit recall applies, so the evals replay
/// grades the shipped order. `None` is the unstaged order.
pub fn recall_selection_staged(
    query: &str,
    active: &[MemoryEntry],
    haystack: Haystack,
    staging: Option<&Staging>,
) -> (Vec<String>, bool) {
    let terms = haystack.terms(query);
    let refs: Vec<&MemoryEntry> = active.iter().collect();
    let (mut selected, partial) = select_terms(&terms, &refs, true, haystack, staging);
    if !partial {
        selected.sort_by(|(a, _), (b, _)| full_match_cmp(haystack, staging, a, b));
    }
    (
        selected.into_iter().map(|(e, _)| e.id.clone()).collect(),
        partial,
    )
}

#[allow(clippy::too_many_arguments)]
fn recall_ledger_inner(
    root: &Path,
    query: &str,
    ledger: &MemoryLedger,
    present: bool,
    sync_status: Option<String>,
    limit: Option<usize>,
    view: Option<&crate::memory_lifecycle::LifecycleView>,
    include_hidden: bool,
    conflicts: Option<&BTreeSet<String>>,
    haystack: Haystack,
    staging: Option<&Staging>,
    exclude_rare: bool,
    now_ns: i128,
    admit: Option<Admit<'_>>,
) -> (MemoryRecall, usize) {
    let terms = haystack.terms(query);
    let mut active = active_entries(ledger);
    // Conflict counts every active entry under a key, hidden ones included: the key is still
    // taken for `record`. A given set was computed the same way over the whole ledger.
    let mut counts: HashMap<&str, usize> = HashMap::new();
    if conflicts.is_none() {
        for entry in &active {
            *counts.entry(&entry.key).or_default() += 1;
        }
    }
    let in_conflict = |key: &str| match conflicts {
        Some(keys) => keys.contains(key),
        None => counts.get(key).is_some_and(|n| *n > 1),
    };
    let state_of = |id: &str| view.and_then(|v| v.state_of(id));
    if !include_hidden {
        active.retain(|entry| !state_of(&entry.id).is_some_and(|s| s.is_hidden()));
    }
    // The session-start pool drops `rare` entries before the sort, the cut and the omitted
    // count.
    if let Some(staging) = staging.filter(|_| exclude_rare) {
        active.retain(|entry| !staging.is_rare(&entry.id));
    }
    let make_hit = |entry: &MemoryEntry, matched_terms: Option<Vec<String>>| {
        let source = if entry.unsourced {
            Err("unsourced".into())
        } else {
            source_bytes(root, Path::new(&entry.source))
        };
        let (source_line_status, source_line_now) = match (
            if entry.unsourced {
                None
            } else {
                entry.source_line_sha256.as_ref()
            },
            &source,
        ) {
            (None, _) => (None, None),
            (Some(expected), Ok(bytes)) => {
                let (status, now) = locate_line(bytes, entry.source_line, expected);
                (Some(status.to_string()), now)
            }
            (Some(_), Err(_)) => (Some("source_missing".to_string()), None),
        };
        let source_file_changed = source
            .as_ref()
            .ok()
            .map(|bytes| hash(bytes) != entry.source_sha256);
        let evidence_status = if in_conflict(entry.key.as_str()) {
            "conflict"
        } else if entry.unsourced {
            "unsourced"
        } else {
            match (source_file_changed, source_line_status.as_deref()) {
                (None, _) => "source_missing",
                (Some(_), Some("same_line")) => "source_unchanged",
                (Some(_), Some("moved")) => "source_moved",
                (Some(_), Some(_)) => "source_changed",
                (Some(false), None) => "source_unchanged",
                (Some(true), None) => "source_changed",
            }
        };
        let stage = staging.and_then(|s| s.get(&entry.id));
        let hidden = state_of(&entry.id).filter(|s| s.is_hidden());
        let lifecycle = match hidden {
            Some(state) => Some(state.as_str().to_string()),
            None => (stage == Some(Stage::Rare)).then(|| Stage::Rare.as_str().to_string()),
        };
        // What a `restore` needs to be judged by: the event that hid it.
        let release = hidden.and_then(|state| {
            let history = &view?.entries.get(&entry.id)?.history;
            crate::memory_lifecycle::release_of(state, history)
                .cloned()
                .map(Box::new)
        });
        MemoryHit {
            entry: entry.clone(),
            matched_terms,
            evidence_status: evidence_status.to_string(),
            source_file_changed,
            source_line_status,
            source_line_now,
            lifecycle,
            scope: None,
            origin_project: None,
            // #29: display-only waiting expiry — the hit carries the date only when it
            // is already past; ordering is untouched (see docs/memory.md).
            waiting_until: expired_waiting_until(entry, now_ns),
            stage,
            long_rare: staging.is_some_and(|s| s.long_rare.contains(&entry.id)),
            release,
        }
    };
    if limit.is_some() {
        active.sort_by(|a, b| b.recorded_at.cmp(&a.recorded_at).then(b.id.cmp(&a.id)));
        if let (Some(_), Some(admit)) = (staging, admit) {
            // The first refusal closes the priority: later corrections are not measured, because
            // measuring reads the cited source file.
            let mut open = true;
            let (mut lead, rest): (Vec<_>, Vec<_>) = active.drain(..).partition(|entry| {
                if open && entry.corrected.is_some() {
                    open = admit(&make_hit(entry, None));
                    return open;
                }
                false
            });
            lead.extend(rest);
            active = lead;
        }
    }
    let omitted = limit.map_or(0, |n| active.len().saturating_sub(n));
    if let Some(n) = limit {
        active.truncate(n);
    }
    let (selected, partial) = select_terms(&terms, &active, limit.is_none(), haystack, staging);
    let mut hits = Vec::new();
    for (entry, matched_terms) in selected {
        hits.push(make_hit(entry, matched_terms));
    }
    if !partial {
        hits.sort_by(|a, b| full_match_cmp(haystack, staging, &a.entry, &b.entry));
    }
    (
        MemoryRecall {
            ledger_status: if present { "present" } else { "absent" }.into(),
            sync_status,
            match_kind: partial.then(|| "partial".into()),
            hits,
            lifecycle_unreadable: None,
            lifecycle_hint: None,
            global_match_kind: None,
            global_omitted: None,
            staging_read: if staging.is_some() {
                StagingRead::Done
            } else {
                StagingRead::Off
            },
        },
        omitted,
    )
}

pub(crate) fn new_entry(
    root: &Path,
    key: &str,
    claim: &str,
    source: &Path,
    source_line: usize,
    supersedes: Option<&str>,
) -> Result<MemoryEntry, String> {
    let key = key.trim();
    let claim = claim.trim();
    if key.is_empty() || claim.is_empty() {
        return Err("key and claim must be nonempty".into());
    }
    let bytes = source_bytes(root, source)?;
    let source_text = std::str::from_utf8(&bytes).map_err(|_| "source is not UTF-8")?;
    if source_line == 0
        || source_text
            .lines()
            .nth(source_line - 1)
            .is_none_or(|line| line.trim().is_empty())
    {
        return Err("source line does not exist".into());
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("clock error: {e}"))?
        .as_nanos();
    let source_name = source.to_string_lossy().to_string();
    let source_sha256 = hash(&bytes);
    let id =
        hash(format!("{key}\0{claim}\0{source_name}\0{source_sha256}\0{timestamp}").as_bytes());
    Ok(MemoryEntry {
        id,
        key: key.to_string(),
        claim: claim.to_string(),
        source: source_name,
        source_line,
        source_sha256,
        unsourced: false,
        source_line_sha256: line_hash(&bytes, source_line),
        recorded_at: timestamp.to_string(),
        supersedes: supersedes.map(str::to_string),
        resolves: Vec::new(),
        recorded_machine: Some(crate::usage::machine_id().to_string()),
        recorded_machine_source: Some(crate::usage::machine_id_source().to_string()),
        origin_project: None,
        origin_entry: None,
        waiting_until: None,
        corrected: None,
    })
}

pub(crate) fn new_unsourced_entry(key: &str, claim: &str) -> Result<MemoryEntry, String> {
    let key = key.trim();
    let claim = claim.trim();
    if key.is_empty() || claim.is_empty() {
        return Err("key and claim must be nonempty".into());
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("clock error: {e}"))?
        .as_nanos();
    let id = hash(format!("{key}\0{claim}\0{timestamp}").as_bytes());
    Ok(MemoryEntry {
        source: format!(".cort-unsourced/{id}"),
        source_line: 1,
        source_sha256: String::new(),
        source_line_sha256: None,
        unsourced: true,
        id,
        key: key.into(),
        claim: claim.into(),
        recorded_at: timestamp.to_string(),
        supersedes: None,
        resolves: Vec::new(),
        recorded_machine: Some(crate::usage::machine_id().to_string()),
        recorded_machine_source: Some(crate::usage::machine_id_source().to_string()),
        origin_project: None,
        origin_entry: None,
        waiting_until: None,
        corrected: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recall_fixture(id: &str, key: &str, claim: &str, recorded_at: &str) -> MemoryEntry {
        serde_json::from_value(serde_json::json!({
            "id": id, "key": key, "claim": claim, "recorded_at": recorded_at,
            "source": "unused", "source_line": 1, "source_sha256": "", "unsourced": true
        }))
        .unwrap()
    }

    #[test]
    fn waiting_until_marks_only_expired_hits() {
        // #29: a past waiting date rides the hit; a future one and none ride nothing.
        let mut past = recall_fixture("1", "ap101-index", "wait DBA index", "1");
        past.waiting_until = Some("2000-01-01".into());
        let mut future = recall_fixture("2", "other-key", "wait DBA index", "2");
        future.waiting_until = Some("2999-01-01".into());
        let plain = recall_fixture("3", "third-key", "wait DBA index", "3");
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![past, future, plain],
        };
        let recall = recall_ledger(Path::new("."), "wait DBA index", &ledger, true, None);
        let by_id: std::collections::HashMap<&str, serde_json::Value> = recall
            .hits
            .iter()
            .map(|h| (h.entry.id.as_str(), serde_json::to_value(h).unwrap()))
            .collect();
        assert_eq!(by_id["1"]["waiting_until"], serde_json::json!("2000-01-01"));
        assert!(by_id["2"].get("waiting_until").is_none(), "{}", by_id["2"]);
        assert!(by_id["3"].get("waiting_until").is_none(), "{}", by_id["3"]);
        // The shape rule: plausible month/day only.
        assert!(valid_waiting_until("2026-12-11"));
        assert!(!valid_waiting_until("2026-13-01"));
        assert!(!valid_waiting_until("2026-12-32"));
        assert!(!valid_waiting_until("2026/12/11"));
        assert!(!valid_waiting_until("2026-12-1"));
    }

    /// Measuring a correction reads its cited source file, so a ledger of many corrections must
    /// not be read whole at session start.
    #[test]
    fn corrections_after_the_first_refusal_are_not_measured() {
        let entries = (0..50)
            .map(|i| {
                let mut entry = recall_fixture(&format!("{i:02}"), &format!("k{i}"), "c", "1");
                entry.corrected = Some("no, like this".into());
                entry
            })
            .collect();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries,
        };
        let mut asked = 0;
        let mut admit = |_: &MemoryHit| {
            asked += 1;
            asked <= 2
        };
        let staging = Staging::default();
        let (recall, omitted) = recall_ledger_for_hook(
            Path::new("."),
            &ledger,
            None,
            Some(&staging),
            true,
            &mut admit,
        );
        assert_eq!((recall.hits.len(), omitted), (20, 30));
        assert_eq!(asked, 3);
    }

    #[test]
    fn key_haystack_ignores_claim_text() {
        let entries = vec![
            recall_fixture("1", "deploy-plan", "nuc runs it", "1"),
            recall_fixture("2", "other", "deploy plan", "2"),
        ];
        let (ids, _) = recall_selection_in("deploy", &entries, Haystack::Key);
        assert_eq!(ids, vec!["1".to_string()]);
        let (ids, _) = recall_selection_in("deploy", &entries, Haystack::KeyClaim);
        assert_eq!(ids.len(), 2);
    }

    /// #52: without the score, ties fell to the alphabet and an old entry came before the current
    /// one. A key scan stays alphabetical.
    #[test]
    fn full_matches_go_newest_first_and_key_scans_by_key() {
        let old = recall_fixture("1", "a-deploy", "deploy old", "2026-01-01T00:00:00Z");
        let new = recall_fixture("2", "b-deploy", "deploy new", "2026-02-01T00:00:00Z");
        let ids = |hay| recall_selection_in("deploy", &[old.clone(), new.clone()], hay).0;
        assert_eq!(ids(Haystack::KeyClaim), ["2", "1"]);
        assert_eq!(ids(Haystack::Key), ["1", "2"]);
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![old.clone(), new.clone()],
        };
        let recall = recall_ledger(Path::new("."), "deploy", &ledger, true, None);
        let shown: Vec<&str> = recall.hits.iter().map(|h| h.entry.id.as_str()).collect();
        assert_eq!(shown, ["2", "1"]);
    }

    #[test]
    fn key_haystack_applies_to_the_partial_rule() {
        let entries = vec![
            recall_fixture("1", "deploy-plan", "x", "1"),
            recall_fixture("2", "other", "deploy nuc", "2"),
        ];
        let (ids, partial) = recall_selection_in("deploy zzz", &entries, Haystack::Key);
        assert!(partial);
        assert_eq!(ids, vec!["1".to_string()]);
        let (ids, partial) = recall_selection_in("deploy zzz", &entries, Haystack::KeyClaim);
        assert!(partial);
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn ascii_upper_case_in_claim_matches() {
        let entries = vec![recall_fixture("1", "k", "Deploy PLAN", "1")];
        let (ids, _) = recall_selection_in("deploy", &entries, Haystack::KeyClaim);
        assert_eq!(ids, vec!["1".to_string()]);
    }

    #[test]
    fn partial_terms_matches_select_terms_rule() {
        let terms: Vec<String> = ["the", "a", "部署", "部署", "nuc"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            partial_terms(&terms),
            vec!["部署".to_string(), "nuc".to_string()]
        );
    }

    #[test]
    fn recall_selection_agrees_with_recall_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let entries = vec![
            recall_fixture("2", "z", "alpha beta", "2"),
            recall_fixture("1", "a", "alpha beta", "1"),
            recall_fixture("3", "partial", "alpha", "3"),
        ];
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: entries.clone(),
        };
        for query in ["ALPHA beta", "alpha gamma", "nothing here"] {
            let json = serde_json::to_value(recall_ledger(dir.path(), query, &ledger, true, None))
                .unwrap();
            let ids: Vec<String> = json["hits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["id"].as_str().unwrap().to_string())
                .collect();
            let (selected, partial) = recall_selection(query, &entries);
            assert_eq!(selected, ids, "{query}");
            assert_eq!(partial, json["match"] == "partial", "{query}");
        }
    }

    #[test]
    fn recall_all_terms_keeps_normal_output_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![
                recall_fixture("2", "z", "alpha beta", "2"),
                recall_fixture("1", "a", "alpha beta", "1"),
                recall_fixture("3", "partial", "alpha", "3"),
            ],
        };
        let json =
            serde_json::to_value(recall_ledger(dir.path(), "ALPHA beta", &ledger, true, None))
                .unwrap();
        assert!(json.get("match").is_none());
        let hits = json["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["key"], "z");
        assert_eq!(hits[1]["key"], "a");
        assert!(hits.iter().all(|hit| hit.get("matched_terms").is_none()));
    }

    #[test]
    fn recall_partial_matches_mixed_language_query() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![
                recall_fixture(
                    "1",
                    "time budgets measured first",
                    "hook timeout on CI",
                    "1",
                ),
                recall_fixture("2", "unrelated", "another subject", "2"),
            ],
        };
        let json = serde_json::to_value(recall_ledger(
            dir.path(),
            "hook timeout 5 秒 CI 時間預算",
            &ledger,
            true,
            None,
        ))
        .unwrap();
        assert_eq!(json["match"], "partial");
        assert_eq!(json["hits"].as_array().unwrap().len(), 1);
        assert_eq!(
            json["hits"][0]["matched_terms"],
            serde_json::json!(["hook", "timeout", "ci"])
        );
        assert_eq!(json["hits"][0]["evidence_status"], "unsourced");
    }

    #[test]
    fn recall_partial_excludes_below_half_and_counts_distinct_terms() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![
                recall_fixture("1", "one", "alpha", "1"),
                recall_fixture("2", "two", "alpha beta", "2"),
            ],
        };
        let json = serde_json::to_value(recall_ledger(
            dir.path(),
            "alpha alpha beta gamma delta",
            &ledger,
            true,
            None,
        ))
        .unwrap();
        assert_eq!(json["hits"].as_array().unwrap().len(), 1);
        assert_eq!(
            json["hits"][0]["matched_terms"],
            serde_json::json!(["alpha", "beta"])
        );
    }

    fn staging_of(stages: &[(&str, Stage)]) -> Staging {
        Staging {
            stages: stages.iter().map(|(id, s)| (id.to_string(), *s)).collect(),
            long_rare: Default::default(),
        }
    }

    fn staged(
        query: &str,
        entries: &[MemoryEntry],
        staging: Option<&Staging>,
    ) -> Vec<serde_json::Value> {
        let dir = tempfile::tempdir().unwrap();
        let view = lifecycle_view(entries, vec![], true);
        let recall = recall_ledger_view_staged(
            dir.path(),
            query,
            &ledger_of(entries),
            true,
            None,
            Some(&view),
            false,
            None,
            Haystack::KeyClaim,
            staging,
            NOW,
        );
        json_of(recall)["hits"].as_array().unwrap().clone()
    }

    fn ids(hits: &[serde_json::Value]) -> Vec<&str> {
        hits.iter().map(|h| h["id"].as_str().unwrap()).collect()
    }

    #[test]
    fn full_matches_order_rare_last_then_long_term_then_recency() {
        let entries = [
            recall_fixture("rare", "aaa", "alpha beta", "9"),
            recall_fixture("short", "bbb", "alpha beta", "8"),
            recall_fixture("long", "ccc", "alpha beta", "1"),
        ];
        let staging = staging_of(&[
            ("rare", Stage::Rare),
            ("short", Stage::ShortTerm),
            ("long", Stage::LongTerm),
        ]);
        let hits = staged("alpha beta", &entries, Some(&staging));
        assert_eq!(ids(&hits), ["long", "short", "rare"]);
        assert_eq!(hits[2]["lifecycle"], "rare");
        assert_eq!(hits[2]["claim"], "alpha beta", "a rare hit is shown whole");
        assert!(hits[0].get("lifecycle").is_none() && hits[1].get("lifecycle").is_none());
        assert_eq!(
            ids(&staged("alpha beta", &entries, None)),
            ["rare", "short", "long"]
        );
    }

    #[test]
    fn partial_matches_rank_matched_terms_above_stage() {
        let entries = [
            recall_fixture("three", "aaa", "alpha beta gamma", "01"),
            recall_fixture("rare", "bbb", "alpha beta", "99"),
            recall_fixture("short", "ccc", "alpha beta", "50"),
            recall_fixture("long", "ddd", "alpha beta", "02"),
        ];
        let staging = staging_of(&[
            ("three", Stage::Rare),
            ("rare", Stage::Rare),
            ("short", Stage::ShortTerm),
            ("long", Stage::LongTerm),
        ]);
        let hits = staged("alpha beta gamma delta", &entries, Some(&staging));
        assert_eq!(ids(&hits), ["three", "long", "short", "rare"]);
    }

    #[test]
    fn the_session_cut_leaves_rare_out_and_keeps_corrections_past_the_20() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries: Vec<MemoryEntry> = (1..=22)
            .map(|i| {
                recall_fixture(
                    &format!("e{i:02}"),
                    &format!("k{i:02}"),
                    "claim",
                    &format!("{i:02}"),
                )
            })
            .collect();
        entries[0].corrected = Some("no, it is B".into());
        let ledger = ledger_of(&entries);
        let staging = staging_of(&[("e01", Stage::LongTerm), ("e22", Stage::Rare)]);
        let view = lifecycle_view(&entries, vec![], true);
        let (shown, omitted) = recall_ledger_for_hook(
            dir.path(),
            &ledger,
            Some(&view),
            Some(&staging),
            true,
            &mut |_| true,
        );
        let ids: Vec<&str> = shown.hits.iter().map(|h| h.entry.id.as_str()).collect();
        assert_eq!(ids.len(), 20);
        assert!(!ids.contains(&"e22"), "{ids:?}");
        assert!(
            ids.contains(&"e01"),
            "the oldest correction is in the cut: {ids:?}"
        );
        // 22 entries, 1 rare, 20 shown: the rare one is not counted as omitted.
        assert_eq!(omitted, 1);
        // Unstaged, the cut is recency alone.
        let (plain, omitted) =
            recall_ledger_for_hook(dir.path(), &ledger, None, None, true, &mut |_| true);
        let ids: Vec<&str> = plain.hits.iter().map(|h| h.entry.id.as_str()).collect();
        assert!(ids.contains(&"e22") && !ids.contains(&"e01"), "{ids:?}");
        assert_eq!(omitted, 2);
    }

    #[test]
    fn recall_partial_caps_and_orders_by_matches_recency_and_id() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![
                recall_fixture("z", "z", "alpha beta gamma", "01"),
                recall_fixture("b", "b", "alpha beta", "05"),
                recall_fixture("a", "a", "alpha beta", "05"),
                recall_fixture("c", "c", "alpha beta", "04"),
                recall_fixture("d", "d", "alpha beta", "03"),
                recall_fixture("e", "e", "alpha beta", "02"),
            ],
        };
        let recall = recall_ledger(dir.path(), "alpha beta gamma delta", &ledger, true, None);
        assert_eq!(
            recall
                .hits
                .iter()
                .map(|hit| hit.entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["z", "a", "b", "c", "d"]
        );
    }

    #[test]
    fn recall_partial_ignores_function_words_and_lone_ascii() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![
                recall_fixture("1", "deployed version", "machines run the build", "1"),
                recall_fixture("2", "noise", "nothing to do with the 5 others", "2"),
            ],
        };
        let json = serde_json::to_value(recall_ledger(
            dir.path(),
            "deploy to the 5 server",
            &ledger,
            true,
            None,
        ))
        .unwrap();
        assert_eq!(json["match"], "partial");
        assert_eq!(json["hits"].as_array().unwrap().len(), 1);
        assert_eq!(json["hits"][0]["key"], "deployed version");
        assert_eq!(
            json["hits"][0]["matched_terms"],
            serde_json::json!(["deploy"])
        );
        let only_noise =
            serde_json::to_value(recall_ledger(dir.path(), "to the 7", &ledger, true, None))
                .unwrap();
        assert_eq!(only_noise["match"], "partial");
        assert!(only_noise["hits"].as_array().unwrap().is_empty());
    }

    #[test]
    fn recall_partial_ascii_terms_start_words_and_keep_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![recall_fixture("1", "choice", "decision hooks", "1")],
        };
        let recall = recall_ledger(dir.path(), "ci missing", &ledger, true, None);
        assert_eq!(recall.match_kind.as_deref(), Some("partial"));
        assert!(recall.hits.is_empty());
        let recall = recall_ledger(dir.path(), "hook missing", &ledger, true, None);
        assert_eq!(recall.hits.len(), 1);
        assert_eq!(recall.hits[0].matched_terms, Some(vec!["hook".into()]));
        // The all-terms match still permits substrings inside ASCII words.
        let recall = recall_ledger(dir.path(), "ci decision", &ledger, true, None);
        assert!(recall.match_kind.is_none());
        assert_eq!(recall.hits.len(), 1);
    }

    #[test]
    fn recall_partial_counts_cjk_terms() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![recall_fixture("1", "budget", "總時間預算以秒計算", "1")],
        };
        // Only the two CJK terms match; dropping them as noise would leave 0 of 2.
        let json = serde_json::to_value(recall_ledger(
            dir.path(),
            "秒 時間預算 hook alpha",
            &ledger,
            true,
            None,
        ))
        .unwrap();
        assert_eq!(json["match"], "partial");
        assert_eq!(
            json["hits"][0]["matched_terms"],
            serde_json::json!(["秒", "時間預算"])
        );
    }

    #[test]
    fn recall_single_missing_term_stays_empty() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![recall_fixture("1", "key", "claim", "1")],
        };
        let json = serde_json::to_value(recall_ledger(dir.path(), "missing", &ledger, true, None))
            .unwrap();
        assert!(json.get("match").is_none());
        assert!(json["hits"].as_array().unwrap().is_empty());
    }

    #[test]
    fn recall_empty_query_and_hook_keep_normal_output() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![
                recall_fixture("2", "z", "claim", "2"),
                recall_fixture("1", "a", "claim", "1"),
            ],
        };
        let normal = serde_json::to_value(recall_ledger(
            dir.path(),
            "",
            &ledger,
            true,
            Some("shared_database".into()),
        ))
        .unwrap();
        let (hook, omitted) =
            recall_ledger_for_hook(dir.path(), &ledger, None, None, true, &mut |_| true);
        assert_eq!(omitted, 0);
        assert_eq!(serde_json::to_value(hook).unwrap(), normal);
        assert!(normal.get("match").is_none());
        assert_eq!(normal["hits"][0]["key"], "z");
        assert!(normal["hits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|hit| hit.get("matched_terms").is_none()));
    }

    #[test]
    fn unsourced_body_is_readable_by_old_field_set() {
        #[derive(Deserialize)]
        struct OldEntry {
            id: String,
            key: String,
            claim: String,
            source: String,
            source_line: usize,
            source_sha256: String,
            recorded_at: String,
        }
        let entry = new_unsourced_entry("key", "claim").unwrap();
        let body = serde_json::to_string(&entry).unwrap();
        let old: OldEntry = serde_json::from_str(&body).unwrap();
        assert!(
            !old.id.is_empty()
                && !old.key.is_empty()
                && !old.claim.is_empty()
                && !old.recorded_at.is_empty()
        );
        assert!(
            safe_relative(Path::new(&old.source))
                && old.source_line > 0
                && old.source_sha256.is_empty()
        );
        let dir = tempfile::tempdir().unwrap();
        assert!(source_bytes(dir.path(), Path::new(&old.source)).is_err());
        validate(
            &MemoryLedger {
                schema: SCHEMA,
                entries: vec![entry],
            },
            Scope::Whole,
        )
        .unwrap();
    }

    #[test]
    fn origin_fields_are_absent_by_default_and_ignored_by_an_old_field_set() {
        // a14: pre-feature rows serialize byte-identically (fields absent, never null),
        // and an old build reading a global body keeps the entry.
        let plain = new_unsourced_entry("key", "claim").unwrap();
        let body = serde_json::to_string(&plain).unwrap();
        assert!(!body.contains("origin_project") && !body.contains("origin_entry"));
        let mut global = plain.clone();
        global.origin_project = Some("a".repeat(64));
        global.origin_entry = Some("b".repeat(64));
        let body = serde_json::to_string(&global).unwrap();
        #[derive(Deserialize)]
        struct OldEntry {
            id: String,
            key: String,
            claim: String,
            recorded_at: String,
        }
        let old: OldEntry = serde_json::from_str(&body).unwrap();
        assert_eq!(old.id, global.id);
        assert_eq!(old.key, "key");
        assert_eq!(old.claim, "claim");
        assert_eq!(old.recorded_at, global.recorded_at);
        // a global body round-trips through the new field set.
        let back: MemoryEntry = serde_json::from_str(&body).unwrap();
        assert_eq!(back.origin_project, global.origin_project);
        assert_eq!(back.origin_entry, global.origin_entry);
    }

    #[test]
    fn validate_refuses_a_blank_origin() {
        let mut entry = recall_fixture("1", "k", "claim", "1");
        for blank in ["", "   "] {
            entry.origin_project = Some(blank.into());
            assert!(
                validate(
                    &MemoryLedger {
                        schema: SCHEMA,
                        entries: vec![entry.clone()],
                    },
                    Scope::Whole,
                )
                .is_err(),
                "origin_project {blank:?}"
            );
            entry.origin_project = None;
            entry.origin_entry = Some(blank.into());
            assert!(
                validate(
                    &MemoryLedger {
                        schema: SCHEMA,
                        entries: vec![entry.clone()],
                    },
                    Scope::Whole,
                )
                .is_err(),
                "origin_entry {blank:?}"
            );
            entry.origin_entry = None;
        }
        entry.origin_project = Some("a".repeat(64));
        validate(
            &MemoryLedger {
                schema: SCHEMA,
                entries: vec![entry],
            },
            Scope::Whole,
        )
        .unwrap();
    }

    #[test]
    fn line_evidence_and_file_change_are_reported_independently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("decision.md");
        fs::write(&path, "Heading\nDecision\nOther\n").unwrap();
        let entry = new_entry(dir.path(), "k", "claim", Path::new("decision.md"), 2, None).unwrap();
        let mut ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![entry.clone()],
        };
        let check = |ledger: &MemoryLedger, status: &str, file_changed: Option<bool>| {
            let hits = recall_ledger(dir.path(), "k", ledger, true, None).hits;
            assert_eq!(hits[0].evidence_status, status);
            assert_eq!(
                serde_json::to_value(&hits[0])
                    .unwrap()
                    .get("source_file_changed")
                    .and_then(|v| v.as_bool()),
                file_changed
            );
        };
        check(&ledger, "source_unchanged", Some(false));
        fs::write(&path, "Heading\nDecision\nOther edited\n").unwrap();
        check(&ledger, "source_unchanged", Some(true));
        fs::write(&path, "Intro\nHeading\nDecision\nOther\n").unwrap();
        check(&ledger, "source_moved", Some(true));
        assert_eq!(
            recall_ledger(dir.path(), "k", &ledger, true, None).hits[0].source_line_now,
            Some(3)
        );
        fs::write(&path, "Heading\nEdited\nOther\n").unwrap();
        check(&ledger, "source_changed", Some(true));
        ledger.entries[0].source_line_sha256 = None;
        fs::write(&path, "Heading\nDecision\nOther edited\n").unwrap();
        check(&ledger, "source_changed", Some(true));
        fs::write(&path, "Heading\nDecision\nOther\n").unwrap();
        check(&ledger, "source_unchanged", Some(false));
        let mut other = entry;
        other.id = "different".into();
        ledger.entries.push(other);
        check(&ledger, "conflict", Some(false));
        fs::remove_file(&path).unwrap();
        check(&ledger, "conflict", None);
        ledger.entries.pop();
        check(&ledger, "source_missing", None);
    }

    #[test]
    fn a_changed_source_is_disclosed_and_a_correction_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("decision.md"), "Use option A.\n").unwrap();
        let first = new_entry(
            dir.path(),
            "deployment",
            "Option A",
            Path::new("decision.md"),
            1,
            None,
        )
        .unwrap();
        let mut ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![first.clone()],
        };
        let hit = &recall_ledger(dir.path(), "deployment", &ledger, true, None).hits[0];
        assert_eq!(hit.evidence_status, "source_unchanged");
        fs::write(dir.path().join("decision.md"), "Use option B.\n").unwrap();
        let hit = &recall_ledger(dir.path(), "deployment", &ledger, true, None).hits[0];
        assert_eq!(hit.evidence_status, "source_changed");
        let second = new_entry(
            dir.path(),
            "deployment",
            "Option B",
            Path::new("decision.md"),
            1,
            Some(&first.id),
        )
        .unwrap();
        ledger.entries.push(second.clone());
        validate(&ledger, Scope::Whole).unwrap();
        let hits = recall_ledger(dir.path(), "deployment", &ledger, true, None).hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.id, second.id);
        assert_eq!(hits[0].evidence_status, "source_unchanged");
    }

    #[test]
    fn a_line_that_only_moved_is_located_and_a_rewritten_line_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("README.md");
        fs::write(&path, "# Title\nThe database is harnessuse.\n").unwrap();
        let entry = new_entry(
            dir.path(),
            "memory database",
            "harnessuse",
            Path::new("README.md"),
            2,
            None,
        )
        .unwrap();
        let ledger = MemoryLedger {
            schema: SCHEMA,
            entries: vec![entry],
        };
        let recall = |dir: &Path| recall_ledger(dir, "database", &ledger, true, None).hits;

        fs::write(&path, "# Title\n\nIntro.\n\nThe database is harnessuse.\n").unwrap();
        let hit = &recall(dir.path())[0];
        assert_eq!(hit.evidence_status, "source_moved");
        assert_eq!(hit.source_line_status.as_deref(), Some("moved"));
        assert_eq!(hit.source_line_now, Some(5));

        fs::write(
            &path,
            "The database is harnessuse.\n# Title\nThe database is harnessuse.\n",
        )
        .unwrap();
        let hit = &recall(dir.path())[0];
        assert_eq!(hit.evidence_status, "source_changed");
        assert_eq!(hit.source_line_status.as_deref(), Some("moved_ambiguous"));
        assert_eq!(hit.source_line_now, None);

        fs::write(&path, "# Title\nThe database is cortex-v5.\n").unwrap();
        let hit = &recall(dir.path())[0];
        assert_eq!(hit.evidence_status, "source_changed");
        assert_eq!(hit.source_line_status.as_deref(), Some("changed"));
        assert_eq!(hit.source_line_now, None);
    }

    #[test]
    fn new_rows_name_their_machine_and_old_rows_still_parse() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("d.md"), "Use A.\n").unwrap();
        let entry = new_entry(dir.path(), "k", "A", Path::new("d.md"), 1, None).unwrap();
        assert_eq!(
            entry.recorded_machine.as_deref(),
            Some(crate::usage::machine_id())
        );
        let mut body = serde_json::to_value(&entry).unwrap();
        let fields = body.as_object_mut().unwrap();
        fields.remove("recorded_machine");
        fields.remove("recorded_machine_source");
        let old: MemoryEntry = serde_json::from_value(body).unwrap();
        assert_eq!(old.recorded_machine, None);
    }

    const DAY_NS: i128 = crate::memory_tiers::DAY_NS;
    const NOW: i128 = 2_000_000 * DAY_NS;

    fn lifecycle_event(
        id: &str,
        kind: &str,
        entry: Option<&str>,
        at: i128,
    ) -> crate::memory_lifecycle::LifecycleEvent {
        serde_json::from_value(serde_json::json!({
            "id": id, "kind": kind, "entry": entry, "recorded_at": at.to_string()
        }))
        .unwrap()
    }

    /// Fresh entries recorded a day before `NOW`, the switch turned on two days before.
    fn fresh(id: &str, key: &str, claim: &str) -> MemoryEntry {
        recall_fixture(id, key, claim, &(NOW - DAY_NS).to_string())
    }

    fn lifecycle_view(
        entries: &[MemoryEntry],
        events: Vec<(&str, &str, &str)>,
        switch_on: bool,
    ) -> crate::memory_lifecycle::LifecycleView {
        let ledger = MemoryLedger {
            entries: entries.to_vec(),
            ..MemoryLedger::default()
        };
        let mut all = Vec::new();
        if switch_on {
            all.push(lifecycle_event("on1", "on", None, NOW - 2 * DAY_NS));
        }
        for (n, (kind, entry, _)) in events.iter().enumerate() {
            all.push(lifecycle_event(
                &format!("ev{n}"),
                kind,
                Some(entry),
                NOW - DAY_NS / 2 + n as i128,
            ));
        }
        crate::memory_lifecycle::fold(&ledger, all, 0)
    }

    fn ledger_of(entries: &[MemoryEntry]) -> MemoryLedger {
        MemoryLedger {
            entries: entries.to_vec(),
            ..MemoryLedger::default()
        }
    }

    fn json_of(recall: MemoryRecall) -> serde_json::Value {
        serde_json::to_value(recall).unwrap()
    }

    #[test]
    fn hidden_entries_do_not_change_partial_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let x = fresh("x1", "kx", "alpha only");
        let y = fresh("y1", "ky", "beta only");
        let both = [x.clone(), y.clone()];
        let view = lifecycle_view(&both, vec![("archive", "y1", "")], true);
        let with_view = recall_ledger_view(
            dir.path(),
            "alpha beta",
            &ledger_of(&both),
            true,
            None,
            Some(&view),
            false,
            None,
        );
        let without = recall_ledger(dir.path(), "alpha beta", &ledger_of(&[x]), true, None);
        assert_eq!(with_view.match_kind.as_deref(), Some("partial"));
        assert_eq!(json_of(with_view), json_of(without));
    }

    #[test]
    fn hidden_full_match_falls_back_to_partial_on_visible() {
        let dir = tempfile::tempdir().unwrap();
        let x = fresh("x1", "kx", "alpha only");
        let y = fresh("y1", "ky", "alpha beta");
        let both = [x, y];
        let view = lifecycle_view(&both, vec![("archive", "y1", "")], true);
        let recall = recall_ledger_view(
            dir.path(),
            "alpha beta",
            &ledger_of(&both),
            true,
            None,
            Some(&view),
            false,
            None,
        );
        assert_eq!(recall.match_kind.as_deref(), Some("partial"));
        let ids: Vec<_> = recall.hits.iter().map(|h| h.entry.id.as_str()).collect();
        assert_eq!(ids, ["x1"]);
    }

    #[test]
    fn wrong_full_match_falls_back_to_partial_and_labels_under_all() {
        let dir = tempfile::tempdir().unwrap();
        let x = fresh("x1", "kx", "alpha only");
        let y = fresh("y1", "ky", "alpha beta");
        let both = [x, y];
        let view = lifecycle_view(&both, vec![("wrong", "y1", "")], true);
        assert_eq!(
            view.state_of("y1"),
            Some(crate::memory_lifecycle::State::Wrong)
        );
        // The only full-term match is wrong: the answer falls through to the visible partial.
        let recall = recall_ledger_view(
            dir.path(),
            "alpha beta",
            &ledger_of(&both),
            true,
            None,
            Some(&view),
            false,
            None,
        );
        assert_eq!(recall.match_kind.as_deref(), Some("partial"));
        let ids: Vec<_> = recall.hits.iter().map(|h| h.entry.id.as_str()).collect();
        assert_eq!(ids, ["x1"]);
        // --all still shows it, labelled with its state.
        let all = json_of(recall_ledger_view(
            dir.path(),
            "alpha beta",
            &ledger_of(&both),
            true,
            None,
            Some(&view),
            true,
            None,
        ));
        // Under --all the full-term selection is the wrong entry alone (no partial mixing),
        // labelled with its state.
        let hits = all["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["id"], "y1");
        assert_eq!(hits[0]["lifecycle"], "wrong");
        // The SessionStart view (the hook's read) excludes it too.
        let (shown, _) = recall_ledger_for_hook(
            dir.path(),
            &ledger_of(&both),
            Some(&view),
            None,
            true,
            &mut |_| true,
        );
        let ids: Vec<_> = shown.hits.iter().map(|h| h.entry.id.as_str()).collect();
        assert_eq!(ids, ["x1"]);
    }

    #[test]
    fn hidden_high_scorers_do_not_crowd_out_visible_partial() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = vec![recall_fixture(
            "vis",
            "kv",
            "alpha beta",
            &(NOW - 5 * DAY_NS).to_string(),
        )];
        let mut events = Vec::new();
        for n in 0..6 {
            entries.push(recall_fixture(
                &format!("h{n}"),
                &format!("kh{n}"),
                "alpha beta gamma",
                &(NOW - DAY_NS).to_string(),
            ));
        }
        for n in 0..6 {
            events.push(("archive", ["h0", "h1", "h2", "h3", "h4", "h5"][n], ""));
        }
        let view = lifecycle_view(&entries, events, true);
        let recall = recall_ledger_view(
            dir.path(),
            "alpha beta gamma delta",
            &ledger_of(&entries),
            true,
            None,
            Some(&view),
            false,
            None,
        );
        assert_eq!(recall.match_kind.as_deref(), Some("partial"));
        let ids: Vec<_> = recall.hits.iter().map(|h| h.entry.id.as_str()).collect();
        assert_eq!(ids, ["vis"]);
    }

    #[test]
    fn include_hidden_labels_archived() {
        let dir = tempfile::tempdir().unwrap();
        let x = fresh("x1", "kx", "alpha live");
        let y = fresh("y1", "ky", "alpha shelved");
        let both = [x, y];
        let view = lifecycle_view(&both, vec![("archive", "y1", "")], true);
        let all = json_of(recall_ledger_view(
            dir.path(),
            "alpha",
            &ledger_of(&both),
            true,
            None,
            Some(&view),
            true,
            None,
        ));
        let hits = all["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        for hit in hits {
            match hit["id"].as_str().unwrap() {
                "y1" => assert_eq!(hit["lifecycle"], "archived"),
                _ => assert!(hit.get("lifecycle").is_none(), "{hit}"),
            }
        }
        let hidden = json_of(recall_ledger_view(
            dir.path(),
            "alpha",
            &ledger_of(&both),
            true,
            None,
            Some(&view),
            false,
            None,
        ));
        assert_eq!(hidden["hits"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn healthy_hits_serialize_without_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let entries = [fresh("x1", "kx", "alpha"), fresh("y1", "ky", "alpha two")];
        let view = lifecycle_view(&entries, vec![], true);
        assert!(view.enabled);
        let plain = json_of(recall_ledger(
            dir.path(),
            "alpha",
            &ledger_of(&entries),
            true,
            None,
        ));
        let viewed = json_of(recall_ledger_view(
            dir.path(),
            "alpha",
            &ledger_of(&entries),
            true,
            None,
            Some(&view),
            false,
            None,
        ));
        assert_eq!(plain, viewed);
        assert!(!viewed.to_string().contains("lifecycle"));
    }

    #[test]
    fn disabled_view_is_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let entries = [fresh("x1", "kx", "alpha"), fresh("y1", "ky", "alpha two")];
        let view = lifecycle_view(&entries, vec![("archive", "y1", "")], false);
        assert!(!view.enabled);
        for include_hidden in [false, true] {
            let plain = serde_json::to_string(&recall_ledger(
                dir.path(),
                "alpha",
                &ledger_of(&entries),
                true,
                None,
            ))
            .unwrap();
            let viewed = serde_json::to_string(&recall_ledger_view(
                dir.path(),
                "alpha",
                &ledger_of(&entries),
                true,
                None,
                Some(&view),
                include_hidden,
                None,
            ))
            .unwrap();
            assert_eq!(plain, viewed);
        }
    }

    #[test]
    fn conflict_counts_hidden_partner() {
        let dir = tempfile::tempdir().unwrap();
        let entries = [
            fresh("x1", "same", "alpha live"),
            fresh("y1", "same", "alpha old"),
        ];
        let view = lifecycle_view(&entries, vec![("archive", "y1", "")], true);
        let json = json_of(recall_ledger_view(
            dir.path(),
            "alpha",
            &ledger_of(&entries),
            true,
            None,
            Some(&view),
            false,
            None,
        ));
        let hits = json["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["id"], "x1");
        assert_eq!(hits[0]["evidence_status"], "conflict");
    }

    #[test]
    fn only_hidden_matches_reads_as_no_match() {
        let dir = tempfile::tempdir().unwrap();
        let entries = [
            fresh("x1", "kx", "unrelated"),
            fresh("y1", "ky", "zebra shelved"),
        ];
        let view = lifecycle_view(&entries, vec![("drop", "y1", "")], true);
        let plain = json_of(recall_ledger(
            dir.path(),
            "zebra",
            &ledger_of(&entries[..1]),
            true,
            None,
        ));
        let hidden = json_of(recall_ledger_view(
            dir.path(),
            "zebra",
            &ledger_of(&entries),
            true,
            None,
            Some(&view),
            false,
            None,
        ));
        assert_eq!(plain, hidden);
        assert_eq!(hidden["ledger_status"], "present");
        let all = json_of(recall_ledger_view(
            dir.path(),
            "zebra",
            &ledger_of(&entries),
            true,
            None,
            Some(&view),
            true,
            None,
        ));
        assert_eq!(all["hits"][0]["lifecycle"], "dropped");
    }
}
