//! Candidate projects for a session that started outside any project (#28).
//!
//! When `hook-wake` or `cort wake` runs in a directory with no git origin and no
//! `CORT_MEMORY_PROJECT`, there is no project to read — but the session may still be
//! recognizably attached to one. This module gathers candidates from five sources,
//! strongest first: it merges by project, marks each basis trusted or not, and
//! reports `unique`, `ambiguous`, `conflict` or `untrusted`. Nothing here writes to
//! the shared database. Since #30 exactly one trusted project with a local root
//! (`unique`) is auto-read by the caller — a hand-run `cort wake` read-only, the
//! hook under its normal claim rules — while every other status keeps the
//! read-only suggestion (`cort wake --root <root>`) refusal.
//!
//! Sources: (a) a local session→project registry this binary writes whenever a hook
//! resolves a project for a payload session, validated against the root's current
//! origin before it is trusted; (b) a shared-database read of `project_roles` for
//! leases/events naming this session; (c) `afk-coordinator/` forward records matched
//! through (d)'s resolved projects; (d) claudecat's own `fleet-sessions.json` cache
//! (read-if-present only — absence is a silent no-op, and cort never reads
//! claudecat's database); (e) this machine's local index registry, untrusted.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::memory_store::LedgerError;

pub const REGISTRY_MAX_AGE_NS: i128 = 30 * 86_400_000_000_000;
pub const AFK_MAX_AGE_S: i64 = 7 * 86_400;
pub const CLAUDECAT_MAX_AGE_S: i64 = 7 * 86_400;

const LOCAL_TRUSTED_SOURCES: [&str; 5] = [
    "session_registry",
    "afk_coordinator",
    "claudecat_tmux",
    "claudecat_session",
    "claudecat_unique_host",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Basis {
    pub source: String,
    pub trusted: bool,
    pub age_s: Option<i64>,
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CoordinatorSnap {
    pub host: Option<String>,
    pub state: String,
    pub last_seen: String,
    pub held_by_this_session: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub project_id: String,
    pub root: Option<String>,
    pub name: Option<String>,
    pub bases: Vec<Basis>,
    pub coordinator: Option<CoordinatorSnap>,
}

impl Candidate {
    fn trusted(&self) -> bool {
        self.bases.iter().any(|b| b.trusted)
    }

    pub fn basis_text(&self) -> String {
        self.bases
            .iter()
            .filter(|b| b.trusted)
            .map(basis_label)
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "project_id": self.project_id,
            "root": self.root,
            "bases": self.bases.iter().map(|b| {
                let mut v = json!({"source": b.source, "trusted": b.trusted});
                if let Some(age) = b.age_s {
                    v["age_s"] = json!(age);
                }
                if let Some(note) = &b.note {
                    v["note"] = json!(note);
                }
                v
            }).collect::<Vec<_>>(),
        });
        if let Some(name) = &self.name {
            out["name"] = json!(name);
        }
        out["coordinator"] = match &self.coordinator {
            Some(c) => json!({
                "host": c.host,
                "state": c.state,
                "last_seen": c.last_seen,
                "held_by_this_session": c.held_by_this_session,
            }),
            None => Value::Null,
        };
        out
    }
}

fn basis_label(b: &Basis) -> String {
    let label = match b.source.as_str() {
        "session_registry" => "session registry (validated)",
        "database_session" => "shared database: this session appears in the project's roles",
        "afk_coordinator" => "afk-coordinator record (fresh)",
        "claudecat_tmux" => "claudecat session registration matched by tmux pane",
        "claudecat_session" => {
            "claudecat session registration (no window specified) matched by tmux session"
        }
        "claudecat_unique_host" => {
            "claudecat session registration: the only project registered for this host"
        }
        "index_registry" => "indexed on this machine, not linked to this session",
        other => other,
    };
    let age = b.age_s.map(|s| {
        if s >= 86_400 {
            format!(", {}d old", s / 86_400)
        } else if s >= 3_600 {
            format!(", {}h old", s / 3_600)
        } else {
            format!(", {s}s old")
        }
    });
    format!("{label}{}", age.unwrap_or_default())
}

/// Everything the resolvers need from the environment, as plain values so tests can
/// drive the merge without touching the host's data directories. `indexed` is
/// `(path, name)` from `db::list_projects()`; `tmux_target` is the resolved
/// `session:window` string, already looked up by the caller. `home` expands a
/// leading `~/` (or bare `~`) in a claudecat cache dir (#30); empty means no home,
/// so such rows simply do not resolve.
#[derive(Clone, Debug)]
pub struct Inputs {
    pub data_dir: PathBuf,
    pub claudecat_dir: PathBuf,
    pub indexed: Vec<(String, String)>,
    pub tmux_target: Option<String>,
    pub host: String,
    pub now_ns: i128,
    pub home: PathBuf,
}

impl Inputs {
    pub fn now_s(&self) -> i64 {
        i64::try_from(self.now_ns / 1_000_000_000).unwrap_or(i64::MAX)
    }
}

pub(crate) fn claudecat_data_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("CLAUDECAT_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    if let Some(x) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(x).join("claudecat");
    }
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => PathBuf::from(h).join(".local/share/claudecat"),
        _ => PathBuf::from(".claudecat"),
    }
}

/// The tmux `session:window` this process's pane sits in, when `TMUX_PANE` names one.
/// Bounded: a pane that cannot answer inside the budget is no answer at all.
pub fn tmux_target() -> Option<String> {
    let pane = std::env::var("TMUX_PANE")
        .ok()
        .filter(|p| !p.trim().is_empty())?;
    run_tmux_display(&pane)
}

fn run_tmux_display(pane: &str) -> Option<String> {
    let mut child = std::process::Command::new("tmux")
        .args([
            "display-message",
            "-p",
            "-t",
            pane,
            "#{session_name}:#{window_name}",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // The tests' stub `tmux` went unanswered in 500 ms on a busy MacBook (2026-12-28), so a debug
    // build waits longer; a release build, the one hooks run, keeps the 500 ms.
    let limit = if cfg!(debug_assertions) { 5000 } else { 500 };
    let deadline = std::time::Instant::now() + Duration::from_millis(limit);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => return None,
        }
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Production inputs: this machine's real directories and index registry. `indexed`
/// is skipped when false (the hook path never opens every index database).
pub fn production_inputs(with_index: bool) -> Inputs {
    let indexed = if with_index {
        crate::db::list_projects()
            .into_iter()
            .filter_map(|entry| match entry {
                crate::db::ProjectEntry::Indexed(row) => Some((row.path, row.name)),
                crate::db::ProjectEntry::Unreadable { .. } => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    Inputs {
        data_dir: crate::data_dir::data_dir(),
        claudecat_dir: claudecat_data_dir(),
        indexed,
        tmux_target: tmux_target(),
        host: crate::measure::host_name(),
        now_ns: crate::afk_snapshot::now_ns(),
        home: std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_default(),
    }
}

// ---- (a) the session registry ---------------------------------------------------

fn registry_path(data_dir: &Path, session: &str) -> PathBuf {
    data_dir.join("session-projects").join(format!(
        "{}.json",
        crate::memory::hash(session.trim().as_bytes())
    ))
}

/// Record that `session` resolved `root` (project `project_id`) just now. A write
/// failure is a silent degrade: hooks must always exit 0.
pub fn record_session_project(data_dir: &Path, session: &str, project_id: &str, root: &Path) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let body = json!({
        "project_id": project_id,
        "root": root.to_string_lossy(),
        "resolved_at_ns": crate::afk_snapshot::now_ns(),
    });
    let _ = crate::data_dir::write_atomic(&registry_path(data_dir, session), &body.to_string());
}

#[derive(Clone, Debug)]
struct Raw {
    project_id: String,
    root: Option<String>,
    name: Option<String>,
    basis: Basis,
    coordinator: Option<CoordinatorSnap>,
}

fn registry_raw(inputs: &Inputs, session: &str) -> Option<Raw> {
    let text = std::fs::read_to_string(registry_path(&inputs.data_dir, session)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let project_id = value["project_id"].as_str()?.to_string();
    let root = value["root"].as_str().map(str::to_string);
    let resolved_at_ns = value["resolved_at_ns"].as_i64().map(i128::from);
    let age_s = resolved_at_ns
        .map(|at| i64::try_from((inputs.now_ns - at).max(0) / 1_000_000_000).unwrap_or(i64::MAX));
    let stale = resolved_at_ns.is_none_or(|at| inputs.now_ns - at > REGISTRY_MAX_AGE_NS);
    let root_path = root.as_deref().map(Path::new);
    let (trusted, note) = if stale {
        (
            false,
            Some("stale: registry record older than 30 days".to_string()),
        )
    } else {
        match root_path {
            Some(p) if p.exists() => match crate::memory_store::project_from_git_origin(p) {
                Ok(now_id) if now_id == project_id => (true, None),
                Ok(_) => (
                    false,
                    Some("conflict: the root's origin no longer matches the record".to_string()),
                ),
                Err(_) => (
                    false,
                    Some("conflict: the root's origin cannot be read".to_string()),
                ),
            },
            _ => (
                false,
                Some("stale: the recorded root no longer exists".to_string()),
            ),
        }
    };
    Some(Raw {
        project_id,
        root,
        name: None,
        basis: Basis {
            source: "session_registry".into(),
            trusted,
            age_s,
            note,
        },
        coordinator: None,
    })
}

// ---- (d) claudecat's session cache ----------------------------------------------

fn cell_text(row: &[Value], index: usize) -> Option<String> {
    match row.get(index) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        // The typed cell claudecat's cache stores (#32): `{"type":"text","value":"..."}`,
        // a number `value`, or `{"type":"null"}` / a missing or null `value` as `None`.
        Some(Value::Object(cell)) => {
            let value = cell.get("value")?;
            match value {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                Value::Null => None,
                _ => None,
            }
        }
        _ => None,
    }
}

pub(crate) struct ClaudecatRow {
    pub(crate) project_id: String,
    pub(crate) dir: String,
    name: Option<String>,
    pub(crate) session: Option<String>,
    pub(crate) window: Option<String>,
    /// The row's exported `AIB_NAME` (cell 10), when it set one.
    pub(crate) env: Option<String>,
    /// The row's group cell (16).
    pub(crate) group: Option<String>,
    /// The row's aliases cell (17), comma-separated as claudecat stored them.
    pub(crate) aliases: Option<String>,
}

/// A claudecat cache dir with a leading `~` expanded against `home` (#30): the
/// cache stores the literal `~/...` the launcher saw, so an existence or origin
/// check on those bytes drops a live row. Absolute dirs pass through unchanged;
/// a `~/` row with no home does not resolve at all.
fn expand_home(dir: &str, home: &Path) -> Option<PathBuf> {
    if dir == "~" {
        (!home.as_os_str().is_empty()).then(|| home.to_path_buf())
    } else if let Some(rest) = dir.strip_prefix("~/") {
        (!home.as_os_str().is_empty()).then(|| home.join(rest))
    } else {
        Some(PathBuf::from(dir))
    }
}

/// The fresh raw cell rows of claudecat's cache for this host: the file read, the
/// freshness check and the host filter of [`claudecat_rows`] with no dir resolution, so
/// a caller can resolve git origins only for the rows it needs (#32 §3: the board
/// identity resolves them only for this tmux session's rows). Any decode failure or
/// staleness makes the whole source unavailable — never an error.
fn host_cell_rows(inputs: &Inputs) -> Vec<Vec<Value>> {
    let path = inputs.claudecat_dir.join("fleet-sessions.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(fetched_at) = value["fetched_at"].as_i64() else {
        return Vec::new();
    };
    let age = inputs.now_s().saturating_sub(fetched_at);
    if !(0..=CLAUDECAT_MAX_AGE_S).contains(&age) {
        return Vec::new();
    }
    let Some(rows) = value["rows"].as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| row.as_array())
        // Cell order (claudecat fleet_sessions.rs SESSION_CELLS_OF_HOST_SQL):
        // host, session, window, dir, name, start, ...
        .filter(|cells| cell_text(cells, 0).as_deref() == Some(inputs.host.as_str()))
        .cloned()
        .collect()
}

/// One cell row as a resolved [`ClaudecatRow`]: the dir expanded and existing, the
/// project id from its git origin. `None` when the row does not resolve.
fn resolve_cell_row(cells: &[Value], inputs: &Inputs) -> Option<ClaudecatRow> {
    let dir = cell_text(cells, 3)?;
    let expanded = expand_home(&dir, &inputs.home)?;
    if !expanded.exists() {
        return None;
    }
    let project_id = crate::memory_store::project_from_git_origin(&expanded).ok()?;
    Some(ClaudecatRow {
        project_id,
        dir: expanded.to_string_lossy().into_owned(),
        name: cell_text(cells, 4),
        session: cell_text(cells, 1),
        window: cell_text(cells, 2),
        env: cell_text(cells, 10),
        group: cell_text(cells, 16),
        aliases: cell_text(cells, 17),
    })
}

/// The fresh rows of claudecat's cache for this host, resolved to projects. Any
/// decode failure or staleness makes the whole source unavailable — never an error.
pub(crate) fn claudecat_rows(inputs: &Inputs) -> Vec<ClaudecatRow> {
    host_cell_rows(inputs)
        .iter()
        .filter_map(|cells| resolve_cell_row(cells, inputs))
        .collect()
}

/// [`claudecat_rows`] narrowed before any git origin is resolved (#32): only this host's
/// rows whose session cell is `session`, so the board identity never runs git for
/// unrelated rows. `None` (no tmux session) resolves nothing.
pub(crate) fn claudecat_session_rows(inputs: &Inputs, session: Option<&str>) -> Vec<ClaudecatRow> {
    let Some(session) = session else {
        return Vec::new();
    };
    host_cell_rows(inputs)
        .iter()
        .filter(|cells| cell_text(cells, 1).as_deref() == Some(session))
        .filter_map(|cells| resolve_cell_row(cells, inputs))
        .collect()
}

fn claudecat_raws(inputs: &Inputs) -> Vec<Raw> {
    let rows = claudecat_rows(inputs);
    if rows.is_empty() {
        return Vec::new();
    }
    if let Some(target) = &inputs.tmux_target {
        // tmux session names cannot contain ':', so the first colon splits the
        // target unambiguously (#30).
        let (target_session, target_window) = match target.split_once(':') {
            Some((session, window)) => (session, Some(window)),
            None => (target.as_str(), None),
        };
        // Exact matches win: session and a named window both equal. A row whose
        // window cell is null (or empty) never exact-matches.
        let exact: Vec<Raw> = rows
            .iter()
            .filter(|r| {
                r.session.as_deref() == Some(target_session)
                    && r.window
                        .as_deref()
                        .is_some_and(|w| !w.is_empty() && Some(w) == target_window)
            })
            .map(|r| Raw {
                project_id: r.project_id.clone(),
                root: Some(r.dir.clone()),
                name: r.name.clone(),
                basis: Basis {
                    source: "claudecat_tmux".into(),
                    trusted: true,
                    age_s: None,
                    note: None,
                },
                coordinator: None,
            })
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        // No exact row: same-session rows that never specified a window may
        // still name this pane — but only when they resolve to exactly one
        // distinct project. A named window is never a wildcard, so rows for
        // other windows of this session do not qualify here either.
        let unspecified: Vec<&ClaudecatRow> = rows
            .iter()
            .filter(|r| {
                r.session.as_deref() == Some(target_session)
                    && r.window.as_deref().is_none_or(|w| w.is_empty())
            })
            .collect();
        let mut projects: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for r in &unspecified {
            projects.insert(r.project_id.as_str());
        }
        if projects.len() == 1 {
            let r = unspecified[0];
            return vec![Raw {
                project_id: r.project_id.clone(),
                root: Some(r.dir.clone()),
                name: r.name.clone(),
                basis: Basis {
                    source: "claudecat_session".into(),
                    trusted: true,
                    age_s: None,
                    note: None,
                },
                coordinator: None,
            }];
        }
        // The pane resolved but no row names it (or the unspecified rows name
        // several projects): the unique-host shortcut would be guessing, so no
        // claudecat basis at all.
        return Vec::new();
    }
    let mut projects: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut dirs: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for r in &rows {
        projects.insert(r.project_id.as_str());
        dirs.insert(r.dir.as_str());
    }
    if projects.len() == 1 && dirs.len() == 1 {
        let r = &rows[0];
        return vec![Raw {
            project_id: r.project_id.clone(),
            root: Some(r.dir.clone()),
            name: r.name.clone(),
            basis: Basis {
                source: "claudecat_unique_host".into(),
                trusted: true,
                age_s: None,
                note: None,
            },
            coordinator: None,
        }];
    }
    Vec::new()
}

// ---- (c) afk-coordinator forward records -----------------------------------------

fn afk_raws(inputs: &Inputs, session: &str, known: &[(String, Option<String>)]) -> Vec<Raw> {
    let dir = inputs.data_dir.join("afk-coordinator");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(content) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if content.trim() != session.trim() {
            continue;
        }
        let Some(stem) = entry
            .path()
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
        else {
            continue;
        };
        // The filename is hash(project)[..16]: match it against the projects (d)
        // resolved, the only forward direction available.
        let Some((project_id, root)) = known
            .iter()
            .find(|(id, _)| crate::memory::hash(id.as_bytes())[..16] == stem)
        else {
            continue;
        };
        let age_s = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .map(|modified| {
                let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64);
                match (secs(SystemTime::now()), secs(modified)) {
                    (Ok(now), Ok(at)) => (now - at).max(0),
                    _ => i64::MAX,
                }
            });
        let fresh = age_s.is_some_and(|a| a <= AFK_MAX_AGE_S);
        out.push(Raw {
            project_id: project_id.clone(),
            root: root.clone(),
            name: None,
            basis: Basis {
                source: "afk_coordinator".into(),
                trusted: fresh,
                age_s,
                note: (!fresh).then(|| "stale: coordinator record older than 7 days".to_string()),
            },
            coordinator: None,
        });
    }
    out
}

// ---- (e) the local index registry -------------------------------------------------

fn index_raws(inputs: &Inputs) -> (Vec<Raw>, Vec<String>) {
    let mut raws = Vec::new();
    let mut unresolved_roots = Vec::new();
    for (path, name) in &inputs.indexed {
        let p = Path::new(path);
        match crate::memory_store::project_from_git_origin(p) {
            Ok(project_id) => raws.push(Raw {
                project_id,
                root: Some(path.clone()),
                name: Some(name.clone()),
                basis: Basis {
                    source: "index_registry".into(),
                    trusted: false,
                    age_s: None,
                    note: Some("indexed on this machine, not linked to this session".into()),
                },
                coordinator: None,
            }),
            Err(_) => unresolved_roots.push(path.clone()),
        }
    }
    (raws, unresolved_roots)
}

// ---- the merge ---------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Resolution {
    /// `unique|ambiguous|conflict|untrusted|none`.
    pub status: String,
    pub candidates: Vec<Candidate>,
    /// `checked` when the shared database answered, `unchecked` when it could not
    /// be read (or was not configured) and only local sources spoke.
    pub database: String,
    /// Indexed roots whose own origin does not resolve: shown in the message, never
    /// promoted to candidates.
    pub indexed_roots: Vec<String>,
    /// Project components in the database that did not decode and were isolated.
    pub unreadable_components: usize,
}

/// The one project a `unique` resolution auto-reads (#30): its local root and
/// the trusted-basis text that named it, shown on the brief's `project:` line.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedProject {
    pub root: String,
    pub basis: String,
}

impl Resolution {
    pub fn trusted_unique(&self) -> Option<&Candidate> {
        (self.status == "unique")
            .then(|| self.candidates.iter().find(|c| c.trusted()))
            .flatten()
    }

    /// The candidate #30 auto-reads for a hand-run `cort wake`: the trusted
    /// unique project, when it has a local root to read. A rootless unique
    /// (only the database knows it) keeps the refusal — there is nothing local
    /// to read a brief from.
    pub fn trusted_unique_project(&self) -> Option<ResolvedProject> {
        let candidate = self.trusted_unique()?;
        Some(ResolvedProject {
            root: candidate.root.clone()?,
            basis: candidate.basis_text(),
        })
    }

    /// The trusted-unique candidate when its trust comes from a local source
    /// (registry, fresh afk record, or claudecat): the hook's auto-read gate,
    /// which never does the shared-database full-table read.
    pub fn local_trusted_unique(&self) -> Option<&Candidate> {
        let candidate = self.trusted_unique()?;
        candidate
            .bases
            .iter()
            .any(|b| b.trusted && LOCAL_TRUSTED_SOURCES.contains(&b.source.as_str()))
            .then_some(candidate)
    }

    /// [`Self::local_trusted_unique`] as the auto-read root and basis text.
    pub fn local_trusted_unique_project(&self) -> Option<ResolvedProject> {
        let candidate = self.local_trusted_unique()?;
        Some(ResolvedProject {
            root: candidate.root.clone()?,
            basis: candidate.basis_text(),
        })
    }

    pub fn suggested_commands(&self) -> Vec<String> {
        if self.status == "untrusted" || self.status == "none" {
            return Vec::new();
        }
        self.candidates
            .iter()
            .filter(|c| c.trusted())
            .filter_map(|c| c.root.as_ref())
            .map(|root| format!("cort wake --root {root}"))
            .collect()
    }

    pub fn to_detail(&self, cwd: &Path, message: &str) -> Value {
        json!({
            "message": message,
            "cwd": cwd.to_string_lossy(),
            "status": self.status,
            "database": self.database,
            "candidates": self.candidates.iter().map(Candidate::to_json).collect::<Vec<_>>(),
            "suggested_commands": self.suggested_commands(),
            "indexed_roots": self.indexed_roots,
            "unreadable_components": self.unreadable_components,
        })
    }
}

/// Resolve candidates for `session` at `cwd`. `db` carries the shared-database
/// session matches when that read answered; `database` says whether it did.
pub fn resolve(
    session: &str,
    inputs: &Inputs,
    db: &[crate::role_store::SessionMatch],
    database: &str,
    unreadable_components: usize,
) -> Resolution {
    let mut raws: Vec<Raw> = Vec::new();
    if let Some(raw) = registry_raw(inputs, session) {
        raws.push(raw);
    }
    for m in db {
        raws.push(Raw {
            project_id: m.project.clone(),
            root: None,
            name: None,
            basis: Basis {
                source: "database_session".into(),
                trusted: true,
                age_s: None,
                note: None,
            },
            coordinator: m.coordinator.clone().map(|c| CoordinatorSnap {
                host: c.host,
                state: c.state,
                last_seen: c.last_seen,
                held_by_this_session: c.held_by_this_session,
            }),
        });
    }
    let claudecat = claudecat_raws(inputs);
    // afk records match against every project the cache resolves, not only the
    // rows the tmux/unique-host reduction kept: the record itself is
    // session-specific, so several registered projects do not dilute it.
    let known: Vec<(String, Option<String>)> = claudecat_rows(inputs)
        .iter()
        .map(|r| (r.project_id.clone(), Some(r.dir.clone())))
        .collect();
    raws.extend(afk_raws(inputs, session, &known));
    raws.extend(claudecat);
    let (index_raws, indexed_roots) = index_raws(inputs);
    raws.extend(index_raws);

    let mut by_project: BTreeMap<String, Candidate> = BTreeMap::new();
    for raw in raws {
        let entry = by_project
            .entry(raw.project_id.clone())
            .or_insert_with(|| Candidate {
                project_id: raw.project_id.clone(),
                root: None,
                name: None,
                bases: Vec::new(),
                coordinator: None,
            });
        if entry.root.is_none() {
            entry.root = raw.root.clone();
        }
        if entry.name.is_none() {
            entry.name = raw.name.clone();
        }
        if entry.coordinator.is_none() {
            entry.coordinator = raw.coordinator.clone();
        }
        entry.bases.push(raw.basis);
    }
    let candidates: Vec<Candidate> = by_project.into_values().collect();

    let trusted_projects: Vec<&Candidate> = candidates.iter().filter(|c| c.trusted()).collect();
    let status = if trusted_projects.len() == 1 {
        "unique"
    } else if trusted_projects.len() > 1 {
        // One source naming several projects is ambiguity; several sources each
        // naming a different single project disagree — a conflict.
        let mut per_source: BTreeMap<&str, std::collections::BTreeSet<&str>> = BTreeMap::new();
        for c in &trusted_projects {
            for b in &c.bases {
                if b.trusted {
                    per_source
                        .entry(b.source.as_str())
                        .or_default()
                        .insert(c.project_id.as_str());
                }
            }
        }
        if per_source.values().any(|set| set.len() > 1) {
            "ambiguous"
        } else {
            "conflict"
        }
    } else if candidates.is_empty() {
        "none"
    } else {
        "untrusted"
    };

    Resolution {
        status: status.to_string(),
        candidates,
        database: database.to_string(),
        indexed_roots,
        unreadable_components,
    }
}

/// The error `cort wake` exits with when no project resolves at `cwd`: the
/// `project_unresolved` refusal carrying the candidates when there are any, else
/// today's message with the indexed roots appended. Read-only: this never writes
/// to the ledger and never suggests a claim.
/// Resolve with the shared-database session matches when `ledger` answered:
/// the one read every bare-directory surface shares (#28 candidates, #30's
/// auto-read gate, the refusal below).
pub fn resolve_with_ledger(
    session: &str,
    inputs: &Inputs,
    ledger: Option<&crate::memory_store::Ledger>,
) -> Resolution {
    let (db, database, unreadable) = match ledger {
        Some(ledger) => match crate::role_store::session_matches(ledger, session) {
            Ok((matches, unreadable)) => (matches, "checked", unreadable),
            Err(_) => (Vec::new(), "unchecked", 0),
        },
        None => (Vec::new(), "unchecked", 0),
    };
    resolve(session, inputs, &db, database, unreadable)
}

pub fn unresolved_error(
    session: &str,
    cwd: &Path,
    inputs: &Inputs,
    ledger: Option<&crate::memory_store::Ledger>,
) -> LedgerError {
    let resolution = resolve_with_ledger(session, inputs, ledger);
    if resolution.candidates.is_empty() {
        let mut message = "project needs an origin remote or CORT_MEMORY_PROJECT".to_string();
        if !resolution.indexed_roots.is_empty() {
            message.push_str(&format!(
                "; indexed projects on this machine: {}",
                resolution.indexed_roots.join(", ")
            ));
        }
        return LedgerError::Message(message);
    }
    let message = match resolution.status.as_str() {
        "unique" => {
            let c = resolution
                .trusted_unique()
                .expect("unique has a trusted candidate");
            let shown = c.root.as_deref().unwrap_or(c.project_id.as_str());
            let commands = resolution.suggested_commands();
            if commands.is_empty() {
                format!(
                    "no project at {}; candidate {} ({}) — no local checkout of it on \
                     this machine, so no --root suggestion; start cort in that \
                     project's checkout",
                    cwd.display(),
                    shown,
                    c.basis_text()
                )
            } else {
                format!(
                    "no project at {}; candidate {} ({}) — run: {}",
                    cwd.display(),
                    shown,
                    c.basis_text(),
                    commands.join("; ")
                )
            }
        }
        other => format!(
            "no project at {} and session {} does not resolve to one project ({}; {} candidate(s))",
            cwd.display(),
            session,
            other,
            resolution.candidates.len()
        ),
    };
    LedgerError::Refused {
        code: "project_unresolved",
        message: format!("project_unresolved: {message}"),
        detail: resolution.to_detail(cwd, &format!("project_unresolved: {message}")),
    }
}

/// Local-only resolution for `hook-wake`'s no-project arm: no database read, no
/// index registry — registry, afk records and claudecat only.
pub fn resolve_local_hook(session: &str, inputs: &Inputs) -> Resolution {
    let mut local = inputs.clone();
    local.indexed = Vec::new();
    resolve(session, &local, &[], "unchecked", 0)
}
