//! Cortexyoung-owned cross-machine project memory backed by a shared Turso database.

use crate::memory::{self, Haystack, MemoryEntry, MemoryLedger, MemoryRecall, Scope};
use crate::memory_search::{self, query_terms, QueryTerms, Stage2, StageQuery};
use crate::question::QuestionEvent;
use crate::remind::{EventKind, ReminderEvent};
use crate::remote::{
    Cell, ErrorKind, RemoteDb, RemoteError, Stmt, StmtResult, Transport, UreqTransport,
};
use crate::{notes, notes_upload, usage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS project_memory (project TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (project, id))";
const CREATE_CHAIN_INDEX: &str = "CREATE UNIQUE INDEX IF NOT EXISTS project_memory_chain ON project_memory (project, json_extract(body,'$.key'), coalesce(json_extract(body,'$.supersedes'), json_extract(body,'$.resolves'), ''))";
pub(crate) const CREATE_ALIASES: &str = "CREATE TABLE IF NOT EXISTS project_aliases (old_project TEXT NOT NULL, new_project TEXT NOT NULL, created_at TEXT NOT NULL, machine TEXT NOT NULL, PRIMARY KEY (old_project, new_project))";
pub(crate) const CREATE_QUESTIONS: &str = "CREATE TABLE IF NOT EXISTS project_questions (project TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (project, id))";
pub(crate) const CREATE_REMINDERS: &str = "CREATE TABLE IF NOT EXISTS project_reminders (project TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (project, id))";
pub(crate) const CREATE_ROLES: &str = "CREATE TABLE IF NOT EXISTS project_roles (project TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (project, id))";
pub(crate) const CREATE_HANDOFFS: &str = "CREATE TABLE IF NOT EXISTS project_handoffs (project TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (project, id))";
pub(crate) const CREATE_WAKE_CHECKS: &str = "CREATE TABLE IF NOT EXISTS project_wake_checks (project TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (project, id))";
pub(crate) const CREATE_LIFECYCLE: &str = "CREATE TABLE IF NOT EXISTS project_memory_lifecycle (project TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (project, id))";
pub(crate) const CREATE_PRESENCE: &str = "CREATE TABLE IF NOT EXISTS supervisor_presence (id TEXT NOT NULL PRIMARY KEY, kind TEXT NOT NULL, at_ns TEXT NOT NULL, until_ns TEXT, note TEXT, quote TEXT, host TEXT, session TEXT, harness TEXT, prompt_sha256 TEXT)";
/// 2c §1's use table, landed here with #20 t3's hit writer and completed by 2c t2's cited
/// writer (see `write_hit_rows` and `write_use_row`): one row per `(entry's own project,
/// entry, day, kind)`, provisioned on write exactly as the other tables are.
pub(crate) const CREATE_USE: &str = "CREATE TABLE IF NOT EXISTS project_memory_use (project TEXT NOT NULL, entry TEXT NOT NULL, day TEXT NOT NULL, kind TEXT NOT NULL, PRIMARY KEY (project, entry, day, kind))";

/// Every table the ledger, questions, reminders, roles, handoffs, wake checks, lifecycle,
/// supervisor presence and aliases commands read or write. Sent only when a statement meets a
/// missing table (`pipeline_provisioned`): a `CREATE TABLE IF NOT EXISTS` is a write to the
/// server, and a read that carries one waits behind any open writer.
pub(crate) const SCHEMA: [&str; 10] = [
    CREATE_TABLE,
    CREATE_ALIASES,
    CREATE_QUESTIONS,
    CREATE_REMINDERS,
    CREATE_ROLES,
    CREATE_HANDOFFS,
    CREATE_WAKE_CHECKS,
    CREATE_LIFECYCLE,
    CREATE_PRESENCE,
    CREATE_USE,
];

/// The error a statement gets from a table that does not exist. SQLite says `no such table: x`;
/// TursoDB says `Parse error: no such table: x`. A statement refused this way never ran.
pub(crate) fn missing_table(e: &RemoteError) -> bool {
    e.kind == ErrorKind::Sql
        && e.server_message()
            .is_some_and(|m| m.contains("no such table"))
}

/// The `SCHEMA` statements, as one pipeline's statements.
pub(crate) fn schema_stmts() -> Vec<Stmt> {
    SCHEMA.iter().map(|sql| Stmt::new(*sql, vec![])).collect()
}

/// Run `send`; when it fails on a missing table, create every table (own pipeline, its error
/// returned as is) and run `send` exactly once more.
fn provisioned<T>(
    db: &RemoteDb,
    send: impl Fn() -> Result<T, RemoteError>,
) -> Result<T, RemoteError> {
    match send() {
        Err(e) if missing_table(&e) => {
            // The first send reached the server, so nothing after it may claim "never sent".
            db.pipeline(&schema_stmts())
                .map_err(RemoteError::may_have_been_sent)?;
            send().map_err(RemoteError::may_have_been_sent)
        }
        other => other,
    }
}

/// `db.pipeline(stmts)`, creating the tables first if the server reports one missing.
pub(crate) fn pipeline_provisioned(
    db: &RemoteDb,
    stmts: &[Stmt],
) -> Result<Vec<StmtResult>, RemoteError> {
    provisioned(db, || db.pipeline(stmts))
}

/// `db.execute(sql, args)`, creating the tables first if the server reports one missing. The
/// error means the statement never ran, so the second send cannot double-apply it.
pub(crate) fn execute_provisioned(
    db: &RemoteDb,
    sql: &str,
    args: Vec<Cell>,
) -> Result<StmtResult, RemoteError> {
    provisioned(db, || db.execute(sql, args.clone()))
}
/// The alias component as a recursive CTE named `$g`, with one column `p`, seeded with its one `?`
/// (the project). One text for both forms below, so they cannot drift.
macro_rules! component_cte {
    ($g:literal) => {
        concat!(
            $g,
            "(p) AS (SELECT ? UNION SELECT CASE WHEN a.old_project = ",
            $g,
            ".p THEN a.new_project ELSE a.old_project END FROM project_aliases a JOIN ",
            $g,
            " ON a.old_project = ",
            $g,
            ".p OR a.new_project = ",
            $g,
            ".p)"
        )
    };
}
/// The component as a subquery: `project IN (COMPONENT)`.
pub(crate) const COMPONENT: &str =
    concat!("WITH RECURSIVE ", component_cte!("g"), " SELECT p FROM g");
/// The component as a statement's own top-level CTE, `proj(p)`, read as `(SELECT p FROM proj)`.
/// Named apart from `COMPONENT`'s `g` so a `COMPONENT` nested in the same statement never
/// shadows it.
pub(crate) const COMPONENT_CTE: &str = component_cte!("proj");
#[derive(Debug, Serialize)]
pub struct MemoryConflict {
    pub key: String,
    pub active_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct MemoryStatus {
    pub project_id: String,
    pub project_ids: Vec<String>,
    pub project_id_source: &'static str,
    pub database_url: String,
    pub remote: &'static str,
    pub total_entries: usize,
    pub active_entries: usize,
    pub conflicts: Vec<MemoryConflict>,
    /// Active entries under `GLOBAL_PROJECT` (#20 §10/§11): counted after the fold, in the
    /// global namespace alone. `project_ids` keeps meaning this project's component.
    pub global_entries: usize,
}

/// A search statement the server refused with an SQL error: which trip, which statement of it
/// (its index in the trip's list; `None` for the transaction's own BEGIN or COMMIT), what kind of
/// statement, for a stage which query, and the server's message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatementFailure {
    pub trip: usize,
    pub statement: Option<usize>,
    pub statement_kind: &'static str,
    pub query: Option<usize>,
    pub message: String,
}

impl StatementFailure {
    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "trip": self.trip,
            "statement_kind": self.statement_kind,
            "message": self.message,
        });
        if let Some(at) = self.statement {
            out["statement"] = json!(at);
        }
        if let Some(query) = self.query {
            out["query"] = json!(query);
        }
        out
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum LedgerError {
    Message(String),
    Remote(ErrorKind),
    /// An SQL error from the search read, with the statement the server refused. Only the
    /// search produces it; every other read reports `Remote(ErrorKind::Sql)`.
    RemoteStatement(StatementFailure),
    NotRecorded {
        kind: ErrorKind,
    },
    CommittedUnverified {
        id: String,
        kind: ErrorKind,
        /// The re-read's own message when it carried more than the kind (a role re-read's
        /// invalid row, say); `None` when the kind says it all.
        detail: Option<String>,
    },
    OutcomeUnknown {
        id: String,
        key: Option<String>,
        kind: ErrorKind,
    },
    SupersedesMissing {
        superseded: Vec<String>,
    },
    ChainTaken {
        key: String,
        existing_id: String,
        /// The refused write was a resolution: the user already chose, and another resolution of
        /// the same entries won.
        resolution: bool,
    },
    Conflict {
        id: String,
        key: String,
        active_ids: Vec<String>,
    },
    /// A refusal with a code of its own (the lifecycle verbs'): `code` becomes the error code,
    /// `message` and `detail` the body. Nothing was written.
    Refused {
        code: &'static str,
        message: String,
        detail: Value,
    },
    /// A `cort remind` length bound, counted in characters (issue #14): the CLI
    /// answers `remind_too_long` with the argument, length and limit, never a
    /// `memory_error` frame. Nothing was written.
    TooLong {
        argument: String,
        length: usize,
        limit: usize,
    },
}

impl From<crate::remind::ValidationError> for LedgerError {
    fn from(error: crate::remind::ValidationError) -> Self {
        match error {
            crate::remind::ValidationError::TooLong {
                argument,
                length,
                limit,
            } => LedgerError::TooLong {
                argument,
                length,
                limit,
            },
            crate::remind::ValidationError::Message(m) => LedgerError::Message(m),
        }
    }
}

impl From<String> for LedgerError {
    fn from(value: String) -> Self {
        Self::Message(value)
    }
}

impl From<&str> for LedgerError {
    fn from(value: &str) -> Self {
        Self::Message(value.into())
    }
}

pub struct Ledger {
    db: RemoteDb,
}

impl Ledger {
    pub fn open() -> Result<Self, LedgerError> {
        Self::open_with_timeout(Duration::from_millis(
            crate::collect::CollectConfig::from_env().net_timeout_ms,
        ))
    }

    pub(crate) fn open_with_timeout(timeout: Duration) -> Result<Self, LedgerError> {
        let config = config()?;
        Self::with_transport(
            &config.url,
            &config.token,
            Box::new(UreqTransport { timeout }),
        )
    }

    pub(crate) fn db(&self) -> &RemoteDb {
        &self.db
    }

    #[doc(hidden)]
    pub fn with_transport(
        url: &str,
        token: &str,
        transport: Box<dyn Transport>,
    ) -> Result<Self, LedgerError> {
        Ok(Self {
            db: RemoteDb::new(url, token, transport).map_err(|e| LedgerError::Remote(e.kind))?,
        })
    }

    fn read_bodies(&self, project: &str) -> Result<Vec<String>, LedgerError> {
        Ok(self.read_bodies_with(project, false)?.bodies)
    }

    /// The ledger read, optionally with the lifecycle rows in the same pipeline. It carries no
    /// `CREATE`: the tables are created when the server reports one missing
    /// (`pipeline_provisioned`), so a fresh database answers empty. The lifecycle rows are
    /// returned as raw cells, to be counted rather than failed on.
    fn read_bodies_with(
        &self,
        project: &str,
        with_lifecycle: bool,
    ) -> Result<BodiesRead, LedgerError> {
        // `project` rides along (#20 t2): a component read must be able to name the row's own
        // stored project, or `globalize` cannot stamp an honest `origin_project` for an entry
        // visible only through an alias component.
        let sql =
            format!("SELECT project, body FROM project_memory WHERE project IN ({COMPONENT})");
        let lifecycle_sql =
            format!("SELECT body FROM project_memory_lifecycle WHERE project IN ({COMPONENT})");
        let arg = || vec![Cell::Text(project.into())];
        // Each result is named where its statement is pushed, so appending a statement can
        // never silently shift another's index.
        let mut stmts = Vec::new();
        let bodies_at = stmts.len();
        stmts.push(Stmt::new(&sql, arg()));
        let lifecycle_at = with_lifecycle.then(|| {
            stmts.push(Stmt::new(&lifecycle_sql, arg()));
            stmts.len() - 1
        });
        let mut results =
            pipeline_provisioned(&self.db, &stmts).map_err(|e| LedgerError::Remote(e.kind))?;
        // Defensive: `pipeline()` already guarantees one result per statement.
        if results.len() != stmts.len() {
            return Err(LedgerError::Message("missing remote memory result".into()));
        }
        let server_rows_read = server_rows_read(&results);
        let memory_rows = results[bodies_at].rows.len();
        let lifecycle = lifecycle_at.map(|at| std::mem::take(&mut results[at].rows));
        let projected: Vec<(String, String)> = results[bodies_at]
            .rows
            .iter()
            .map(|row| match (row.first(), row.get(1)) {
                (Some(Cell::Text(project)), Some(Cell::Text(body))) => {
                    Ok((project.clone(), body.clone()))
                }
                _ => Err(LedgerError::Message("invalid remote memory row".into())),
            })
            .collect::<Result<_, _>>()?;
        let projected = merge_projected_bodies(projected).map_err(LedgerError::Message)?;
        let bodies: Vec<String> = projected.iter().map(|(_, body)| body.clone()).collect();
        Ok(BodiesRead {
            bodies,
            projected,
            lifecycle,
            memory_rows,
            server_rows_read,
        })
    }

    fn project_ids(&self, project: &str) -> Result<Vec<String>, LedgerError> {
        let result = self
            .db
            .execute(COMPONENT, vec![Cell::Text(project.into())])
            .map_err(|e| LedgerError::Remote(e.kind))?;
        let mut ids = result
            .rows
            .iter()
            .map(|row| match row.first() {
                Some(Cell::Text(id)) => Ok(id.clone()),
                _ => Err(LedgerError::Message("invalid remote project id row".into())),
            })
            .collect::<Result<Vec<_>, _>>()?;
        ids.sort();
        ids.retain(|id| id != project);
        ids.insert(0, project.to_string());
        Ok(ids)
    }

    pub fn read(&self, project: &str) -> Result<MemoryLedger, LedgerError> {
        ledger_for_read(self.read_bodies(project)?)
    }

    /// `read` plus the project's lifecycle events, from one pipeline. The ledger and its errors
    /// are exactly `read`'s; a lifecycle row that is not a text cell, or whose body does not
    /// decode, is counted as unreadable and never fails the read.
    pub fn read_with_lifecycle(
        &self,
        project: &str,
    ) -> Result<(MemoryLedger, LifecycleRows), LedgerError> {
        self.read_with_lifecycle_counted(project)
            .map(|read| (read.ledger, read.rows))
    }

    /// `read_with_lifecycle`, plus entry id → the stored project of the row that supplied its
    /// winning body (2c §2.3 threading): the `use` verb keys its row by the entry's own project —
    /// an alias sibling's id for an entry that lives under the sibling, `GLOBAL_PROJECT` for a
    /// global — never by the surfacing project.
    pub fn read_with_lifecycle_and_projects(
        &self,
        project: &str,
    ) -> Result<(MemoryLedger, LifecycleRows, HashMap<String, String>), LedgerError> {
        self.read_with_lifecycle_counted(project)
            .map(|read| (read.ledger, read.rows, read.projects))
    }

    /// The component read plus, per entry id, the stored project of the row that supplied the
    /// winning body (#20 t2): `globalize`'s honest `origin_project`.
    fn read_projected_with_lifecycle(
        &self,
        project: &str,
    ) -> Result<(MemoryLedger, LifecycleRows, BTreeMap<String, String>), LedgerError> {
        let read = self.read_bodies_with(project, true)?;
        let ledger = ledger_for_read(read.bodies)?;
        let mut projects = BTreeMap::new();
        for (stored, body) in &read.projected {
            let entry: MemoryEntry = serde_json::from_str(body)
                .map_err(|e| LedgerError::Message(format!("invalid remote memory row: {e}")))?;
            projects.insert(entry.id, stored.clone());
        }
        Ok((
            ledger,
            lifecycle_rows(read.lifecycle.unwrap_or_default()),
            projects,
        ))
    }

    /// `read_with_lifecycle`, and what the read cost.
    fn read_with_lifecycle_counted(&self, project: &str) -> Result<WholeRead, LedgerError> {
        let read = self.read_bodies_with(project, true)?;
        let (memory_rows, server_rows_read) = (read.memory_rows, read.server_rows_read);
        // Per entry id, the stored project of the row that supplied the winning body (#20 t3,
        // 2c §2.3 threading): the hit writer keys use rows by the entry's own project.
        let mut projects = HashMap::new();
        for (stored, body) in &read.projected {
            let entry: MemoryEntry = serde_json::from_str(body)
                .map_err(|e| LedgerError::Message(format!("invalid remote memory row: {e}")))?;
            projects.insert(entry.id, stored.clone());
        }
        Ok(WholeRead {
            ledger: ledger_for_read(read.bodies)?,
            rows: lifecycle_rows(read.lifecycle.unwrap_or_default()),
            memory_rows,
            server_rows_read,
            projects,
        })
    }

    /// Whole-system review's one foreground read (2c §7.1/§7.2): every `project_memory` row,
    /// every lifecycle row and every alias row in three statements of one pipeline — never one
    /// statement per project — grouped client-side into alias components by union-find over the
    /// alias rows. The namespace set is the union of the projects in the first two statements
    /// plus `anchor` (the caller's project, or `GLOBAL_PROJECT` for a `--scope global` review),
    /// which may hold no rows in either table yet (§7.1 step 1: a lifecycle-only namespace and
    /// an empty caller are both visible). Each component's bodies are merged and decoded
    /// separately (`Scope::Whole` per component, the rule every whole read uses), so a decode
    /// failure is captured per component in its `Err` for the caller to isolate — never thrown
    /// across components here. The global namespace is its own partition: an alias edge touching
    /// it is ignored for grouping, since globals are read by scope, not by alias (#20).
    pub fn read_review_components(
        &self,
        anchor: &str,
    ) -> Result<Vec<ReviewComponent>, LedgerError> {
        const MEMORY_SQL: &str = "SELECT project, body FROM project_memory";
        const LIFECYCLE_SQL: &str = "SELECT project, body FROM project_memory_lifecycle";
        const ALIASES_SQL: &str = "SELECT old_project, new_project FROM project_aliases";
        let mut stmts = Vec::new();
        let memory_at = stmts.len();
        stmts.push(Stmt::new(MEMORY_SQL, vec![]));
        let lifecycle_at = stmts.len();
        stmts.push(Stmt::new(LIFECYCLE_SQL, vec![]));
        let aliases_at = stmts.len();
        stmts.push(Stmt::new(ALIASES_SQL, vec![]));
        let results =
            pipeline_provisioned(&self.db, &stmts).map_err(|e| LedgerError::Remote(e.kind))?;
        if results.len() != stmts.len() {
            return Err(LedgerError::Message("missing remote memory result".into()));
        }
        let text = |row: &[Cell], index: usize| match row.get(index) {
            Some(Cell::Text(value)) => Ok(value.clone()),
            _ => Err(LedgerError::Message("invalid remote memory row".into())),
        };
        let mut bodies: Vec<(String, String)> = Vec::new();
        let mut namespaces: BTreeSet<String> = BTreeSet::new();
        for row in &results[memory_at].rows {
            let project = text(row, 0)?;
            namespaces.insert(project.clone());
            bodies.push((project, text(row, 1)?));
        }
        // Raw lifecycle cells, kept per stored project: a non-text body counts unreadable in
        // its own component below, exactly as `lifecycle_rows` counts it for one component.
        let mut lifecycle: Vec<(String, Cell)> = Vec::new();
        for row in &results[lifecycle_at].rows {
            let project = text(row, 0)?;
            namespaces.insert(project.clone());
            let cell = row.get(1).cloned().unwrap_or(Cell::Null);
            lifecycle.push((project, cell));
        }
        // The §7.1 enumeration proper: projects holding memory or lifecycle rows. Alias
        // endpoints join the grouping below as connectors, but an alias-only component (no
        // rows on either side) is not enumerated.
        let row_projects = namespaces.clone();
        let mut aliases: Vec<(String, String)> = Vec::new();
        for row in &results[aliases_at].rows {
            let old = text(row, 0)?;
            let new = text(row, 1)?;
            namespaces.insert(old.clone());
            namespaces.insert(new.clone());
            aliases.push((old, new));
        }
        namespaces.insert(anchor.to_string());

        // Union-find over the namespace set; the global namespace never merges (§7.1 step 4:
        // `GLOBAL_PROJECT` is its own partition).
        let global = global_project();
        let mut parent: BTreeMap<String, String> =
            namespaces.iter().map(|p| (p.clone(), p.clone())).collect();
        fn root(parent: &mut BTreeMap<String, String>, mut p: String) -> String {
            while parent[&p] != p {
                let next = parent[&p].clone();
                parent.insert(p, next.clone());
                p = next;
            }
            p
        }
        for (old, new) in &aliases {
            if old == global || new == global {
                continue;
            }
            let (a, b) = (
                root(&mut parent, old.clone()),
                root(&mut parent, new.clone()),
            );
            if a != b {
                let (keep, drop) = if a < b { (a, b) } else { (b, a) };
                parent.insert(drop, keep);
            }
        }
        let mut by_root: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for p in &namespaces {
            let r = root(&mut parent, p.clone());
            by_root.entry(r).or_default().push(p.clone());
        }
        let mut components: Vec<ReviewComponent> = Vec::new();
        for (rep, mut members) in by_root {
            members.sort();
            if !members
                .iter()
                .any(|m| row_projects.contains(m) || m == anchor)
            {
                continue;
            }
            let member_set: BTreeSet<&str> = members.iter().map(String::as_str).collect();
            let component_bodies: Vec<(String, String)> = bodies
                .iter()
                .filter(|(project, _)| member_set.contains(project.as_str()))
                .cloned()
                .collect();
            let component_lifecycle: Vec<Cell> = lifecycle
                .iter()
                .filter(|(project, _)| member_set.contains(project.as_str()))
                .map(|(_, cell)| cell.clone())
                .collect();
            let data = review_component_data(component_bodies, component_lifecycle);
            components.push(ReviewComponent {
                projects: members,
                representative: rep,
                data,
            });
        }
        // Deterministic order: the anchor's component first is the caller's business; sorted by
        // representative here so two runs over one ledger fold in one order.
        components.sort_by(|a, b| a.representative.cmp(&b.representative));
        Ok(components)
    }

    /// The bounded use-row read whole-system review scores from (2c §7.2's stated bound): rows
    /// for the entries the fold already called due — `entry IN (…)` over the due ids only, never
    /// a full use-table scan. One pipeline however many chunks (400 ids per statement). Returns
    /// `(entry, day, kind)` text triples; decoding is `memory_strength`'s job (§3).
    pub fn read_use_rows(
        &self,
        entries: &[String],
    ) -> Result<Vec<(String, String, String)>, LedgerError> {
        let mut ids: Vec<&String> = entries.iter().collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let stmts: Vec<Stmt> = ids
            .chunks(400)
            .map(|chunk| {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT entry, day, kind FROM project_memory_use WHERE entry IN ({placeholders})"
                );
                Stmt::new(
                    &sql,
                    chunk.iter().map(|id| Cell::Text((*id).clone())).collect(),
                )
            })
            .collect();
        let results =
            pipeline_provisioned(&self.db, &stmts).map_err(|e| LedgerError::Remote(e.kind))?;
        if results.len() != stmts.len() {
            return Err(LedgerError::Message("missing remote memory result".into()));
        }
        let mut rows = Vec::new();
        for result in &results {
            for row in &result.rows {
                let texts = |index: usize| match row.get(index) {
                    Some(Cell::Text(value)) => Ok(value.clone()),
                    _ => Err(LedgerError::Message("invalid remote use row".into())),
                };
                rows.push((texts(0)?, texts(1)?, texts(2)?));
            }
        }
        Ok(rows)
    }

    /// The bounded, NON-provisioning recent-trail read the wake mark-only path uses
    /// (visibility degrade review, 2026-12-16): `read_use_rows`' entry-IN chunks plus
    /// `day >= bound_day`, sent through `pipeline_each` — never a CREATE, so a read-only
    /// hook-wake cannot provision the table as a side effect. Any statement error or
    /// non-text cell fails the whole read; the caller degrades to unmarked. The bound is
    /// a validity bound, not a score input: rows older than it can never raise a
    /// `last_activity` past the long-quiet window (see `trail_bound_day`).
    pub(crate) fn read_recent_use_rows(
        &self,
        entries: &[String],
        bound_day: &str,
    ) -> Result<Vec<(String, String, String)>, LedgerError> {
        let mut ids: Vec<&String> = entries.iter().collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let stmts: Vec<Stmt> = ids
            .chunks(400)
            .map(|chunk| {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT entry, day, kind FROM project_memory_use WHERE entry IN ({placeholders}) AND day >= ?"
                );
                let mut args: Vec<Cell> =
                    chunk.iter().map(|id| Cell::Text((*id).clone())).collect();
                args.push(Cell::Text(bound_day.to_string()));
                Stmt::new(&sql, args)
            })
            .collect();
        let results = self
            .db
            .pipeline_each(&stmts)
            .map_err(|e| LedgerError::Remote(e.kind))?;
        if results.len() != stmts.len() {
            return Err(LedgerError::Message("missing remote memory result".into()));
        }
        let mut rows = Vec::new();
        for result in &results {
            let Ok(stmt) = result else {
                return Err(LedgerError::Message("remote use read failed".into()));
            };
            for row in &stmt.rows {
                let texts = |index: usize| match row.get(index) {
                    Some(Cell::Text(value)) => Ok(value.clone()),
                    _ => Err(LedgerError::Message("invalid remote use row".into())),
                };
                rows.push((texts(0)?, texts(1)?, texts(2)?));
            }
        }
        Ok(rows)
    }
}

/// One alias component of the whole-system review read (2c §7.1): its member project ids, a
/// representative (the caller's id when the component is the caller's, else the smallest member;
/// `GLOBAL_PROJECT` for the global partition), and the component's decoded ledger plus lifecycle
/// events — or the decode error's message when this component alone failed to decode.
pub struct ReviewComponent {
    pub projects: Vec<String>,
    pub representative: String,
    pub data: Result<ReviewComponentData, String>,
}

/// A component that decoded: the merged ledger (`Scope::Whole` over its members), its lifecycle
/// events with the unreadable count, and entry id → the stored project of its winning row (the
/// `project` review labels items with and §6.5's `--project` commands name).
pub struct ReviewComponentData {
    pub ledger: MemoryLedger,
    pub events: Vec<crate::memory_lifecycle::LifecycleEvent>,
    pub unreadable: usize,
    pub entry_projects: HashMap<String, String>,
}

/// Merge and decode one component's bodies exactly as a per-component read does —
/// `merge_projected_bodies` dedup by id, then `ledger_from_bodies(.., Scope::Whole)` — with the
/// alias hint on the failures that carry one. Any failure is this component's `Err` string;
/// the caller isolates it unless the component is its own (§7.1 step 1).
fn review_component_data(
    bodies: Vec<(String, String)>,
    lifecycle: Vec<Cell>,
) -> Result<ReviewComponentData, String> {
    let merged = merge_projected_bodies(bodies).map_err(with_alias_hint)?;
    let body_strings: Vec<String> = merged.iter().map(|(_, body)| body.clone()).collect();
    let ledger = ledger_from_bodies(body_strings, Scope::Whole).map_err(with_alias_hint)?;
    let mut entry_projects = HashMap::new();
    for (stored, body) in &merged {
        let entry: MemoryEntry =
            serde_json::from_str(body).map_err(|e| format!("invalid remote memory row: {e}"))?;
        entry_projects.insert(entry.id, stored.clone());
    }
    let mut texts = Vec::new();
    let mut not_text = 0;
    for cell in lifecycle {
        match cell {
            Cell::Text(body) => texts.push(body),
            _ => not_text += 1,
        }
    }
    let (events, unreadable) = crate::memory_lifecycle::decode_rows(&texts);
    Ok(ReviewComponentData {
        ledger,
        events,
        unreadable: unreadable + not_text,
        entry_projects,
    })
}

/// `read_with_lifecycle`'s answer, and what the read cost: the `project_memory` rows returned
/// (before merging) and the server's `rows_read` over every statement (`server_rows_read`'s rule).
struct WholeRead {
    ledger: MemoryLedger,
    rows: LifecycleRows,
    memory_rows: usize,
    server_rows_read: Option<u64>,
    /// Entry id → the stored project of the row that supplied its winning body.
    projects: HashMap<String, String>,
}

/// The server's `rows_read` summed over `results`, or `None` when any result lacks it: a sum
/// missing a statement would understate the read, and "not reported" must not read as zero.
fn server_rows_read(results: &[StmtResult]) -> Option<u64> {
    results
        .iter()
        .try_fold(0u64, |sum, r| r.rows_read.map(|n| sum.saturating_add(n)))
}

/// Lifecycle rows (first cell = body) to events: a non-text cell is unreadable, then the rest
/// go through `decode_rows`. Shared by every read that folds lifecycle.
pub(crate) fn lifecycle_rows(rows: Vec<Vec<Cell>>) -> LifecycleRows {
    let mut texts = Vec::new();
    let mut not_text = 0;
    for row in rows {
        match row.into_iter().next() {
            Some(Cell::Text(body)) => texts.push(body),
            _ => not_text += 1,
        }
    }
    let (events, unreadable) = crate::memory_lifecycle::decode_rows(&texts);
    LifecycleRows {
        events,
        unreadable: unreadable + not_text,
    }
}

/// What one ledger read returned: merged bodies, their supplying rows' stored projects
/// alongside, and the raw lifecycle rows when asked for.
struct BodiesRead {
    bodies: Vec<String>,
    projected: Vec<(String, String)>,
    lifecycle: Option<Vec<Vec<Cell>>>,
    /// Rows the `project_memory` statement returned, before merging.
    memory_rows: usize,
    server_rows_read: Option<u64>,
}

/// The lifecycle events one read found, and how many rows it could not use.
#[derive(Debug)]
pub struct LifecycleRows {
    pub events: Vec<crate::memory_lifecycle::LifecycleEvent>,
    pub unreadable: usize,
}

/// `read`'s mapping from merged bodies to a ledger, shared with `read_with_lifecycle`.
fn ledger_for_read(bodies: Vec<String>) -> Result<MemoryLedger, LedgerError> {
    ledger_from_bodies(bodies, Scope::Whole)
        .map_err(|message| LedgerError::Message(with_alias_hint(message)))
}

/// A "supersedes missing id" message usually means an alias is missing: say how to add it.
fn with_alias_hint(message: String) -> String {
    if message.contains("supersedes missing id") {
        format!("{message}; re-add the alias with cort memory alias add")
    } else {
        message
    }
}

/// Why a SessionStart read failed: the remote could not be read, or it was read and the ledger
/// it returned does not decode (an integrity problem, not an outage).
#[derive(Debug, PartialEq, Eq)]
pub enum SessionRecallError {
    Remote(ErrorKind),
    LedgerInvalid(String),
}

impl From<ErrorKind> for SessionRecallError {
    fn from(kind: ErrorKind) -> Self {
        SessionRecallError::Remote(kind)
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Config {
    pub(crate) url: String,
    pub(crate) token: String,
}

pub(crate) fn digest(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn config_path() -> PathBuf {
    crate::data_dir::data_dir().join("turso-memory.json")
}

/// Validate a URL/token pair the way every cort Turso client does.
pub(crate) fn validated_config(url: &str, token: &str) -> Result<Config, String> {
    let url = url.trim().trim_end_matches('/');
    if !(url.starts_with("https://") || url.starts_with("turso://") || url.starts_with("libsql://"))
        || token.trim().is_empty()
    {
        return Err("provide a Turso database URL and a nonempty auth token".into());
    }
    Ok(Config {
        url: url.to_string(),
        token: token.trim().to_string(),
    })
}

/// Write a credential file: private to its owner, never through a symlink, atomically renamed.
/// `label` names the file in the symlink error.
pub(crate) fn write_private_config(
    path: &Path,
    config: &Config,
    label: &str,
) -> Result<PathBuf, String> {
    let body = serde_json::to_string(config).map_err(|e| e.to_string())?;
    // A credential file is local to this machine and private to its owner.
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("{label} must not be a symlink"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos();
        let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), stamp));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        use std::io::Write;
        file.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    crate::data_dir::write_atomic(path, &body).map_err(|e| e.to_string())?;
    Ok(path.to_path_buf())
}

pub fn configure(url: &str, token: &str) -> Result<PathBuf, String> {
    let config = validated_config(url, token)?;
    write_private_config(&config_path(), &config, "Turso memory config")
}

/// Move a machine's existing ClaudeCat connection to cort without printing the credential.
/// Both clients can address the same remote `project_memory` rows during the handoff.
pub fn import_config(from: &Path) -> Result<PathBuf, String> {
    if fs::symlink_metadata(from).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("memory config source must not be a symlink".into());
    }
    let body = fs::read_to_string(from).map_err(|e| format!("cannot read memory config: {e}"))?;
    let old: Config =
        serde_json::from_str(&body).map_err(|e| format!("invalid memory config: {e}"))?;
    configure(&old.url, &old.token)
}

fn config() -> Result<Config, String> {
    read_config(
        &config_path(),
        "Turso memory config",
        "Turso memory is not configured; run `cort memory configure --url URL --token-stdin`",
    )
}

/// Session hook's absent config is distinct from an unreadable or malformed config.
pub fn session_config() -> Result<Option<(String, String)>, String> {
    let path = config_path();
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
        Ok(_) => {}
    }
    config().map(|c| Some((c.url, c.token)))
}

/// Legacy replica directory name, retained to find its lock and detect older clients.
pub(crate) const SUBDIR: &str = "turso-memory";

/// Read a credential file written by `write_private_config`, refusing a symlink.
pub(crate) fn read_config(path: &Path, label: &str, unconfigured: &str) -> Result<Config, String> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("{label} must not be a symlink"));
    }
    let body = fs::read_to_string(path).map_err(|_| unconfigured.to_string())?;
    serde_json::from_str(&body).map_err(|e| format!("invalid {label}: {e}"))
}

/// The global-lessons pseudo-project (#20): the namespace whose entries every project reads
/// once #20's recall merge lands. Defined once here, ahead of #20 phase 1, because 2c t1's
/// `--scope global` sugar (`lifecycle_store`) needs the digest verbatim; #20 adopts this
/// helper rather than restating the digest.
pub fn global_project() -> &'static str {
    static GLOBAL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    GLOBAL.get_or_init(|| digest("cort-memory-global-lessons-v1"))
}

/// Which ledger a `record`/`resolve` writes (#20 §2): the caller's project (today's behaviour,
/// byte-identical) or the global-lessons pseudo-project. The target id is threaded through
/// `record_entry` and `resolve_entry` alike, so a global multi-supersede resolves inside the
/// global namespace and never reads or writes the caller's ledger.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecordScope {
    #[default]
    Project,
    Global,
}

impl RecordScope {
    /// The `(target, caller)` pair: the namespace written and the caller's own project id,
    /// which a global entry stamps as `origin_project`. For `Project` they are the same id.
    fn target(self, root: &Path) -> Result<(String, String), LedgerError> {
        let caller = project(root)?;
        let target = match self {
            Self::Project => caller.clone(),
            Self::Global => global_project().to_string(),
        };
        Ok((target, caller))
    }
}

pub fn project(root: &Path) -> Result<String, String> {
    for name in ["CORT_MEMORY_PROJECT", "CLAUDECAT_MEMORY_PROJECT"] {
        if let Ok(value) = std::env::var(name) {
            if !value.trim().is_empty() {
                return Ok(digest(value.trim()));
            }
        }
    }
    project_from_git_origin(root)
}

#[derive(Debug, PartialEq, Eq)]
pub enum SessionProjectError {
    NoProject,
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
enum OriginError {
    NoProject,
    Failed(String),
}

/// Resolve origin once: the ledger may use an explicit project, while notes always use origin.
pub fn session_project_ids(root: &Path) -> Result<(String, String), SessionProjectError> {
    let origin = resolve_git_origin(root);
    if let Some(ledger) = ["CORT_MEMORY_PROJECT", "CLAUDECAT_MEMORY_PROJECT"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
        .map(|v| digest(v.trim()))
    {
        // Without an origin, an explicit ledger project remains readable; no notes use an override.
        return Ok((ledger, origin.unwrap_or_default()));
    }
    let origin = origin.map_err(|error| match error {
        OriginError::NoProject => SessionProjectError::NoProject,
        OriginError::Failed(message) => SessionProjectError::Failed(message),
    })?;
    Ok((origin.clone(), origin))
}

/// Resolve a directory's project identity from its own origin, ignoring the process-wide
/// override that applies only to the current memory command's chosen project.
pub fn project_from_git_origin(root: &Path) -> Result<String, String> {
    resolve_git_origin(root).map_err(|error| match error {
        OriginError::NoProject => "project needs an origin remote or CORT_MEMORY_PROJECT".into(),
        OriginError::Failed(message) => message,
    })
}

fn resolve_git_origin(root: &Path) -> Result<String, OriginError> {
    let output = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .env("LC_ALL", "C")
        .current_dir(root)
        .output()
        .map_err(|e| OriginError::Failed(format!("cannot identify project Git remote: {e}")))?;
    origin_from_output(output)
}

fn origin_from_output(output: std::process::Output) -> Result<String, OriginError> {
    if !output.status.success() {
        let stderr = std::str::from_utf8(&output.stderr).unwrap_or_default();
        if (output.status.code() == Some(128) && stderr.contains("not a git repository"))
            || (output.status.code() == Some(2) && stderr.contains("No such remote 'origin'"))
        {
            return Err(OriginError::NoProject);
        }
        return Err(OriginError::Failed(
            "project needs an origin remote or CORT_MEMORY_PROJECT".into(),
        ));
    }
    let remote =
        String::from_utf8(output.stdout).map_err(|e| OriginError::Failed(e.to_string()))?;
    let remote = remote.trim();
    if remote.is_empty() {
        return Err(OriginError::Failed("empty origin remote".into()));
    }
    Ok(digest(&normalize_remote(remote)))
}

fn project_source() -> &'static str {
    if ["CORT_MEMORY_PROJECT", "CLAUDECAT_MEMORY_PROJECT"]
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|v| !v.trim().is_empty()))
    {
        "explicit"
    } else {
        "git_origin"
    }
}

fn normalize_remote(remote: &str) -> String {
    // Match common Git SSH and HTTPS spellings. A caller can set an explicit project key
    // when its host has case-sensitive paths or uses another remote syntax.
    let remote = remote.trim().trim_end_matches(".git");
    let normalized = if let Some(s) = remote.strip_prefix("git@") {
        s.replace(':', "/")
    } else if let Some(s) = remote.strip_prefix("ssh://git@") {
        s.to_string()
    } else if let Some(s) = remote.strip_prefix("https://") {
        s.to_string()
    } else {
        remote.to_string()
    };
    normalized.to_lowercase()
}

fn require_committed_source(root: &Path, source: &Path) -> Result<(), String> {
    let tracked = Command::new("git")
        .args(["ls-files", "--error-unmatch", "--"])
        .arg(source)
        .current_dir(root)
        .output()
        .map_err(|e| format!("cannot check source in Git: {e}"))?;
    if !tracked.status.success() {
        return Err("cloud memory source must be a tracked, committed file".into());
    }
    let clean = Command::new("git")
        .args(["diff", "--quiet", "HEAD", "--"])
        .arg(source)
        .current_dir(root)
        .status()
        .map_err(|e| format!("cannot compare source with HEAD: {e}"))?;
    if !clean.success() {
        return Err("cloud memory source has uncommitted changes; commit it first".into());
    }
    Ok(())
}

fn merge_bodies(bodies: Vec<String>) -> Result<Vec<String>, String> {
    Ok(merge_projected_bodies(
        bodies
            .into_iter()
            .map(|body| (String::new(), body))
            .collect(),
    )?
    .into_iter()
    .map(|(_, body)| body)
    .collect())
}

/// Dedup `(stored project, body)` pairs by entry id, exactly as `merge_bodies` always did:
/// a collision is two different contents for one id, and the winning body (the most
/// machine-stamped copy) keeps the stored project of the row that supplied it (#20 t2 —
/// that project is `globalize`'s `origin_project`, never the caller's aliased id).
fn merge_projected_bodies(rows: Vec<(String, String)>) -> Result<Vec<(String, String)>, String> {
    let mut groups: BTreeMap<String, Vec<(MemoryEntry, String, String)>> = BTreeMap::new();
    for (project, body) in rows {
        let entry: MemoryEntry =
            serde_json::from_str(&body).map_err(|e| format!("invalid remote memory row: {e}"))?;
        let group = groups.entry(entry.id.clone()).or_default();
        if group.iter().any(|(_, _, old)| !same_claim(old, &body)) {
            return Err(format!(
                "memory id collision: {} is stored under two aliased projects with different content",
                entry.id
            ));
        }
        group.push((entry, project, body));
    }
    Ok(groups
        .into_values()
        .filter_map(|group| {
            group
                .into_iter()
                .max_by_key(|(entry, _, _)| {
                    usize::from(entry.recorded_machine.is_some())
                        + usize::from(entry.recorded_machine_source.is_some())
                })
                .map(|(_, project, body)| (project, body))
        })
        .collect())
}

fn ledger_from_bodies(bodies: Vec<String>, scope: Scope) -> Result<MemoryLedger, String> {
    let mut ledger = MemoryLedger::default();
    for body in bodies {
        ledger.entries.push(
            serde_json::from_str(&body).map_err(|e| format!("invalid remote memory row: {e}"))?,
        );
    }
    // Cloud rows have no append order. Order by supersession, not machine clocks: a correction
    // written on a machine with a slow clock can legitimately predate the entry it replaces.
    ledger.entries.sort_by(|a, b| a.id.cmp(&b.id));
    let mut pending = std::mem::take(&mut ledger.entries);
    let all_ids: BTreeSet<_> = pending.iter().map(|entry| entry.id.clone()).collect();
    for entry in &pending {
        for old in entry.supersedes.iter().chain(entry.resolves.iter()) {
            if scope == Scope::Whole && !all_ids.contains(old) {
                return Err(format!("memory {} supersedes missing id {old}", entry.id));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    while !pending.is_empty() {
        let Some(index) = pending.iter().position(|entry| {
            entry
                .supersedes
                .iter()
                .chain(entry.resolves.iter())
                .all(|old| seen.contains(old) || (scope == Scope::Subset && !all_ids.contains(old)))
        }) else {
            return Err("memory supersession has a missing id or cycle".into());
        };
        let entry = pending.remove(index);
        seen.insert(entry.id.clone());
        ledger.entries.push(entry);
    }
    memory::validate(&ledger, scope)?;
    Ok(ledger)
}

fn not_recorded_read(error: LedgerError) -> LedgerError {
    match error {
        LedgerError::Remote(kind) => LedgerError::NotRecorded { kind },
        other => other,
    }
}

/// Whether a failed write may still have committed. A request that never left
/// (`RemoteError::never_sent`) cannot have committed, whatever its kind. Timeout and Unreachable
/// can arrive after the server applied the statement; so can `Sql`, which also names an
/// undecodable or mis-shaped response and a 5xx whose body carries an `SQLITE_*` code. The other
/// kinds are refusals the server reports before or instead of applying it.
pub(crate) fn outcome_unknown(error: &RemoteError) -> bool {
    !error.never_sent()
        && matches!(
            error.kind,
            ErrorKind::Timeout | ErrorKind::Unreachable | ErrorKind::Sql
        )
}

fn entry_args(project: &str, entry: &MemoryEntry) -> Result<Vec<Cell>, LedgerError> {
    let body = serde_json::to_string(entry).map_err(|e| LedgerError::Message(e.to_string()))?;
    Ok(vec![
        Cell::Text(project.into()),
        Cell::Text(entry.id.clone()),
        Cell::Text(body),
    ])
}

impl Ledger {
    fn write_checked(
        &self,
        project: &str,
        entry: &MemoryEntry,
        sql: &str,
        args: Vec<Cell>,
        superseded: &[String],
        resolution: bool,
    ) -> Result<(), LedgerError> {
        match execute_provisioned(&self.db, sql, args) {
            Ok(result) if result.affected_row_count == 1 => {}
            Ok(result) if result.affected_row_count == 0 => {
                let body = serde_json::to_string(entry)
                    .map_err(|e| LedgerError::Message(e.to_string()))?;
                // The ignored insert wrote nothing; if its cause cannot be read, say only that.
                let found = self.db.execute(
                    "SELECT id FROM project_memory WHERE project = ? AND id <> ? AND json_extract(body,'$.key') = json_extract(?,'$.key') AND coalesce(json_extract(body,'$.supersedes'), json_extract(body,'$.resolves'), '') = coalesce(json_extract(?,'$.supersedes'), json_extract(?,'$.resolves'), '') LIMIT 1",
                    vec![Cell::Text(project.into()), Cell::Text(entry.id.clone()), Cell::Text(body.clone()), Cell::Text(body.clone()), Cell::Text(body)],
                ).map_err(|error| LedgerError::NotRecorded { kind: error.kind })?;
                if let Some(Some(Cell::Text(existing_id))) =
                    found.rows.first().map(|row| row.first())
                {
                    return Err(LedgerError::ChainTaken {
                        key: entry.key.clone(),
                        existing_id: existing_id.clone(),
                        resolution,
                    });
                }
                return if superseded.is_empty() {
                    Err(LedgerError::Message("insert affected no row".into()))
                } else {
                    Err(LedgerError::SupersedesMissing {
                        superseded: superseded.to_vec(),
                    })
                };
            }
            Ok(_) => {
                return Err(LedgerError::Message(
                    "insert affected more than one row".into(),
                ))
            }
            // Ask for the row itself, not the merged ledger: through an alias the same id may
            // already be visible under another project while nothing was written under this one.
            Err(error) if outcome_unknown(&error) => match self.db.execute(
                "SELECT 1 FROM project_memory WHERE project = ? AND id = ?",
                vec![Cell::Text(project.into()), Cell::Text(entry.id.clone())],
            ) {
                Ok(found) if !found.rows.is_empty() => {}
                Ok(_) => return Err(LedgerError::NotRecorded { kind: error.kind }),
                Err(_) => {
                    return Err(LedgerError::OutcomeUnknown {
                        id: entry.id.clone(),
                        key: Some(entry.key.clone()),
                        kind: error.kind,
                    })
                }
            },
            Err(error) => return Err(LedgerError::NotRecorded { kind: error.kind }),
        }
        let after = match self.read(project) {
            Ok(after) => after,
            Err(LedgerError::Remote(kind)) => {
                return Err(LedgerError::CommittedUnverified {
                    id: entry.id.clone(),
                    kind,
                    detail: None,
                })
            }
            Err(LedgerError::Message(message)) => {
                return Err(LedgerError::Message(format!(
                    "{} was committed, but the ledger read back is invalid: {message}",
                    entry.id
                )))
            }
            Err(other) => return Err(other),
        };
        let active_ids: Vec<_> = memory::active_entries(&after)
            .into_iter()
            .filter(|item| item.key == entry.key)
            .map(|item| item.id.clone())
            .collect();
        if (resolution && active_ids.len() != 1) || (!resolution && active_ids.len() > 1) {
            return Err(LedgerError::Conflict {
                id: entry.id.clone(),
                key: entry.key.clone(),
                active_ids,
            });
        }
        Ok(())
    }
}

const SESSION_NOTES: &str = "SELECT n.note_id, n.machine, m.host, n.file_name, n.updated_at FROM harness_notes n LEFT JOIN harness_machines m ON m.machine=n.machine WHERE n.project=? AND n.machine<>? AND n.deleted=0 ORDER BY n.updated_at DESC, n.machine, n.source_dir, n.file_name LIMIT 15";
const SESSION_NOTES_COUNT: &str =
    "SELECT COUNT(*) FROM harness_notes WHERE project=? AND machine<>? AND deleted=0";

const ALL_QUESTIONS: &str = "SELECT q.body FROM project_questions AS q";

fn open_questions(questions: &[crate::question::Question]) -> usize {
    questions
        .iter()
        .filter(|q| q.state == crate::question::State::Open)
        .count()
}

/// The global-lessons read at session start (#20 §4.2): the newest visible cut of
/// `GLOBAL_PROJECT`'s ledger (hidden entries already removed by its fold), the full ledger its
/// `id8` tokens resolve against, and that namespace's own lifecycle fold. `lifecycle` is `None`
/// when the global lifecycle statement was dropped: globals then render with no lifecycle
/// labels, today's disabled behaviour.
#[derive(Clone, Debug)]
pub struct SessionGlobals {
    pub recall: MemoryRecall,
    /// Visible globals past the newest-20 cut, before the renderer's own caps.
    pub omitted: usize,
    pub ledger: MemoryLedger,
    pub lifecycle: Option<crate::memory_lifecycle::LifecycleView>,
}

/// What a session start read: the ledger, other machines' notes, the question bag and the
/// reminder fold.
#[derive(Clone, Debug)]
pub struct SessionRecall {
    pub afk: crate::afk::PresenceRead,
    pub recall: MemoryRecall,
    /// The full component ledger the recall was cut from, kept so the renderer can print each
    /// shown entry's `id8` token (2c §2.2.1, owner ruling A2) — the shortest unique id prefix,
    /// which only the whole ledger can vouch for. Read-only, like every other block here.
    pub ledger: MemoryLedger,
    pub omitted: usize,
    pub notes: Vec<notes_upload::NoteBrief>,
    pub notes_total: usize,
    /// `None` when the questions statement was dropped after an SQL error.
    pub questions: Option<Vec<crate::question::Question>>,
    /// `None` when the reminders statement was dropped after an SQL error.
    pub reminders: Option<Vec<crate::remind::Reminder>>,
    /// False when the answer came from the unaliased retry, whose `= ?` scope is narrower than
    /// the alias component: such a reminder list must never become a snapshot.
    pub reminders_full_scope: bool,
    /// Open questions over every project; `None` when that read was dropped or undecodable.
    pub questions_all: Option<usize>,
    /// The lifecycle fold at the caller's `now_ns`; `None` when the lifecycle statement was
    /// dropped after an SQL error (no table yet) or the answer came from the unaliased retry.
    pub lifecycle: Option<crate::memory_lifecycle::LifecycleView>,
    /// False when the answer came from the unaliased retry, whose `= ?` scope could miss an
    /// `on` or `off` written under another alias id: the lifecycle is then not read at all.
    pub lifecycle_full_scope: bool,
    /// The global-lessons cut (#20 §4.2); `None` when the globals statement was dropped after
    /// an SQL error or its bodies did not decode. Read-only like every other block here: it
    /// writes no use rows (shown is not use, 2c §2.2).
    pub globals: Option<SessionGlobals>,
}

/// Read only, one pipeline of reads -- ledger, notes (two statements), questions,
/// reminders, lifecycle, presence, every-project questions, globals (two statements,
/// #20 §4.2) and the use trails (two statements, visibility degrade 2026-12-16: the
/// project component's `project_memory_use` rows and the global namespace's, pushed last
/// like the globals they serve) -- where every statement keeps its own result and every read is decided
/// from that result alone, never by position. The ledger (step zero) is required: an SQL error
/// there retries the whole pipeline under the unaliased project, and a non-SQL error anywhere
/// fails the whole recall. Notes, questions, reminders, lifecycle and globals are optional: an
/// SQL error at a notes step drops the notes and retries without them -- and without the
/// questions, reminders, lifecycle or globals that failed in the same answer, which are not
/// sent again to fail a second time -- while an SQL error at the questions, reminders,
/// lifecycle or globals step drops that one read (`None`), keeps every other result that
/// arrived with it, and never retries. The lifecycle statement is never sent in the unaliased
/// retry, and neither is the project trail statement (its `= ?` scope could miss an alias's
/// trail rows and read an entry quieter than it is); the two globals statements and the
/// global trail statement bind `GLOBAL_PROJECT` as a literal, alias-independent, so
/// they are sent in every attempt including that retry. A dropped or undecodable trail read
/// drops only its scope's long-quiet exclusion (fail-open to the undegraded shown set).
/// No `CREATE` is ever sent: on a
/// database without the table the read fails with an SQL error, the normal dropped path. An
/// optional read is dropped at most once, and every retry is subject to the remaining-budget
/// rule.
#[doc(hidden)]
pub fn session_recall_with(
    root: &Path,
    db: &RemoteDb,
    machine: &str,
    projects: (&str, &str),
    started: Instant,
    now_ns: i128,
) -> Result<SessionRecall, SessionRecallError> {
    // Before the network wait: nothing after it may spend the watchdog's margin on a subprocess.
    let top = memory::source_root(root);
    let ledger_args = || vec![Cell::Text(projects.0.into())];
    let note_args = || vec![Cell::Text(projects.1.into()), Cell::Text(machine.into())];
    let mut with_notes = true;
    let mut with_questions = true;
    let mut with_reminders = true;
    let mut with_lifecycle = true;
    let mut with_afk = true;
    let mut with_all_questions = true;
    let mut with_globals = true;
    let mut with_global_lifecycle = true;
    let mut with_use = true;
    let mut with_global_use = true;
    let mut retried_alias = false;
    let result = loop {
        if crate::remote::RECALL_DEADLINE.saturating_sub(started.elapsed())
            < Duration::from_millis(200)
        {
            crate::remote::network_budget_exhausted();
            return Err(ErrorKind::Timeout.into());
        }
        let scope = if retried_alias {
            "= ?".to_string()
        } else {
            format!("IN ({COMPONENT})")
        };
        let mut statements = vec![Stmt::new(
            format!("SELECT body FROM project_memory WHERE project {scope}"),
            ledger_args(),
        )];
        // Every statement remembers the index it was pushed at: a dropped read changes the
        // shape of a later answer, so a result can never be taken by position.
        let notes_steps = with_notes.then(|| {
            let at = statements.len();
            statements.push(Stmt::new(SESSION_NOTES, note_args()));
            statements.push(Stmt::new(SESSION_NOTES_COUNT, note_args()));
            (at, at + 1)
        });
        let questions_step = with_questions.then(|| {
            let at = statements.len();
            statements.push(Stmt::new(
                format!("SELECT body FROM project_questions WHERE project {scope}"),
                ledger_args(),
            ));
            at
        });
        let reminders_step = with_reminders.then(|| {
            let at = statements.len();
            statements.push(Stmt::new(
                format!("SELECT body FROM project_reminders WHERE project {scope}"),
                ledger_args(),
            ));
            at
        });
        // Last, so every earlier step keeps its position. Not sent under the unaliased scope:
        // its answer would be ignored. No CREATE: a missing table is an SQL error, which drops
        // this read alone.
        let lifecycle_step = (with_lifecycle && !retried_alias).then(|| {
            let at = statements.len();
            statements.push(Stmt::new(
                format!("SELECT body FROM project_memory_lifecycle WHERE project {scope}"),
                ledger_args(),
            ));
            at
        });
        let afk_step = with_afk.then(|| {
            let at = statements.len();
            statements.push(crate::afk_store::read_stmt());
            at
        });
        // Every project's questions, for the "M in all" count the prompt hook prints (afk §4).
        let all_questions_step = with_all_questions.then(|| {
            let at = statements.len();
            statements.push(Stmt::new(ALL_QUESTIONS, vec![]));
            at
        });
        // Last, so every earlier step keeps its position (#20 §4.2, the lifecycle precedent).
        // Both bind `GLOBAL_PROJECT` as a literal: alias-independent, so they are sent in
        // every attempt including the unaliased retry, unlike the lifecycle statement above.
        let globals_args = || vec![Cell::Text(global_project().to_string())];
        let globals_step = with_globals.then(|| {
            let at = statements.len();
            statements.push(Stmt::new(
                "SELECT body FROM project_memory WHERE project = ?",
                globals_args(),
            ));
            at
        });
        let globals_lifecycle_step = with_global_lifecycle.then(|| {
            let at = statements.len();
            statements.push(Stmt::new(
                "SELECT body FROM project_memory_lifecycle WHERE project = ?",
                globals_args(),
            ));
            at
        });
        // Last, so every earlier step keeps its position (the lifecycle/globals precedent).
        // The hit/use trails the visibility degrade reads to name its quiet-expired set:
        // scoped like the ledger they belong to. The project trail is not sent under
        // the unaliased scope (its answer would be ignored, like lifecycle's); the global
        // trail binds `GLOBAL_PROJECT` as a literal and is sent in every attempt. No
        // CREATE: a missing table fails this read alone, and the exclusion fails open.
        // Validity-only reads: the day bound keeps rows that cannot change any quiet
        // verdict out of the pipeline (`trail_bound_day`, cut at the 60d window — every
        // row that could veto the 7d SessionStart window, #37, is younger still); scores
        // never truncate, but SessionStart computes no scores from these rows.
        let trail_bound = trail_bound_day(now_ns);
        let use_step = (with_use && !retried_alias).then(|| {
            let at = statements.len();
            let mut args = ledger_args();
            args.push(Cell::Text(trail_bound.clone()));
            statements.push(Stmt::new(
                format!(
                    "SELECT entry, day, kind FROM project_memory_use WHERE project {scope} AND day >= ?"
                ),
                args,
            ));
            at
        });
        let global_use_step = with_global_use.then(|| {
            let at = statements.len();
            let mut args = globals_args();
            args.push(Cell::Text(trail_bound.clone()));
            statements.push(Stmt::new(
                "SELECT entry, day, kind FROM project_memory_use WHERE project = ? AND day >= ?",
                args,
            ));
            at
        });
        let results = db.pipeline_each(&statements).map_err(|error| error.kind)?;
        // A non-SQL error in any statement is a whole-recall error, even when an earlier
        // optional statement failed with an SQL error this loop would have answered by
        // dropping one read: every result is scanned for one before the first SQL failure is
        // picked to decide the next move.
        if let Some(kind) = results.iter().find_map(|r| {
            r.as_ref()
                .err()
                .filter(|error| error.kind != ErrorKind::Sql)
                .map(|error| error.kind)
        }) {
            return Err(kind.into());
        }
        let sql_failed = |step: Option<usize>| {
            step.and_then(|at| results.get(at))
                .is_some_and(|r| r.as_ref().is_err_and(|e| e.kind == ErrorKind::Sql))
        };
        let questions_sql_failed = sql_failed(questions_step);
        let reminders_sql_failed = sql_failed(reminders_step);
        let lifecycle_sql_failed = sql_failed(lifecycle_step);
        let afk_sql_failed = sql_failed(afk_step);
        let all_questions_sql_failed = sql_failed(all_questions_step);
        let globals_sql_failed = sql_failed(globals_step);
        let globals_lifecycle_sql_failed = sql_failed(globals_lifecycle_step);
        let use_sql_failed = sql_failed(use_step);
        let global_use_sql_failed = sql_failed(global_use_step);
        // Only SQL failures remain, so the first one's step decides what the loop does about it.
        let Some(step) = results
            .iter()
            .find_map(|r| r.as_ref().err().and_then(|error| error.step))
        else {
            break (
                results,
                notes_steps,
                questions_step,
                reminders_step,
                lifecycle_step,
                afk_step,
                all_questions_step,
                globals_step,
                globals_lifecycle_step,
                use_step,
                global_use_step,
            );
        };
        match step {
            0 if !retried_alias && with_notes && with_questions => retried_alias = true,
            1 | 2 if with_notes => {
                // Questions, reminders or lifecycle that failed in the same answer are already
                // known: drop them with the notes rather than send them again to fail a second
                // time.
                with_notes = false;
                if questions_sql_failed {
                    with_questions = false;
                }
                if reminders_sql_failed {
                    with_reminders = false;
                }
                if afk_sql_failed {
                    with_afk = false;
                }
                if all_questions_sql_failed {
                    with_all_questions = false;
                }
                if lifecycle_sql_failed {
                    with_lifecycle = false;
                }
                if globals_sql_failed {
                    with_globals = false;
                }
                if globals_lifecycle_sql_failed {
                    with_global_lifecycle = false;
                }
                if use_sql_failed {
                    with_use = false;
                }
                if global_use_sql_failed {
                    with_global_use = false;
                }
            }
            // The questions, the reminders or the lifecycle read failed, alone or together:
            // keep the answer; the decode below decides each read from its own result, and
            // none of them retries.
            step if questions_step.is_some_and(|at| at == step)
                || reminders_step.is_some_and(|at| at == step)
                || lifecycle_step.is_some_and(|at| at == step)
                || afk_step.is_some_and(|at| at == step)
                || all_questions_step.is_some_and(|at| at == step)
                || globals_step.is_some_and(|at| at == step)
                || globals_lifecycle_step.is_some_and(|at| at == step)
                || use_step.is_some_and(|at| at == step)
                || global_use_step.is_some_and(|at| at == step) =>
            {
                break (
                    results,
                    notes_steps,
                    questions_step,
                    reminders_step,
                    lifecycle_step,
                    afk_step,
                    all_questions_step,
                    globals_step,
                    globals_lifecycle_step,
                    use_step,
                    global_use_step,
                );
            }
            _ => return Err(ErrorKind::Sql.into()),
        }
    };
    let (
        results,
        notes_steps,
        questions_step,
        reminders_step,
        lifecycle_step,
        afk_step,
        all_questions_step,
        globals_step,
        globals_lifecycle_step,
        use_step,
        global_use_step,
    ) = result;
    // The ledger read is required: every failure path for it was taken inside the loop, so
    // here it is the result every other read rests on.
    let rows = match results.first() {
        Some(Ok(stmt)) => &stmt.rows,
        _ => return Err(ErrorKind::Sql.into()),
    };
    let (note_rows, total) = match notes_steps {
        Some((at, count_at)) => {
            let (Some(Ok(list)), Some(Ok(count))) = (results.get(at), results.get(count_at)) else {
                return Err(ErrorKind::Sql.into());
            };
            let total = match count.rows.first().and_then(|r| r.first()) {
                Some(Cell::Int(n)) if *n >= 0 => *n as usize,
                _ => return Err(ErrorKind::Sql.into()),
            };
            (list.rows.clone(), total)
        }
        None => (Vec::new(), 0),
    };
    // Each optional read speaks for itself: `None` when the loop dropped it or its own
    // statement failed; every other read keeps what it read.
    let question_rows = questions_step
        .and_then(|at| results.get(at))
        .and_then(|result| result.as_ref().ok())
        .map(|stmt| stmt.rows.as_slice());
    let reminder_rows = reminders_step
        .and_then(|at| results.get(at))
        .and_then(|result| result.as_ref().ok())
        .map(|stmt| stmt.rows.as_slice());
    let lifecycle_rows_read = lifecycle_step
        .and_then(|at| results.get(at))
        .and_then(|result| result.as_ref().ok())
        .map(|stmt| stmt.rows.clone());
    let bodies = rows
        .iter()
        .map(|row| match row.first() {
            Some(Cell::Text(s)) => Ok(s.clone()),
            // The statement succeeded: a body that is not text is a ledger that does not decode, as
            // `read` reports it, not an outage.
            _ => Err(SessionRecallError::LedgerInvalid(
                "invalid remote memory row".into(),
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let bodies = merge_bodies(bodies)
        .map_err(|message| SessionRecallError::LedgerInvalid(with_alias_hint(message)))?;
    // The unaliased retry reads one project of a component it could not resolve, so a supersedes
    // naming a row under an alias is absent from it, not invalid.
    let scope = if retried_alias {
        Scope::Subset
    } else {
        Scope::Whole
    };
    let ledger = ledger_from_bodies(bodies, scope)
        .map_err(|message| SessionRecallError::LedgerInvalid(with_alias_hint(message)))?;
    // The fold runs on the caller's `now_ns`, like the questions and reminders folds. A row the
    // build cannot decode is counted by `lifecycle_rows`, never a reason to drop the read.
    let lifecycle = lifecycle_rows_read.map(|rows| {
        let read = lifecycle_rows(rows);
        crate::memory_lifecycle::fold(&ledger, read.events, read.unreadable, now_ns, None)
    });
    // The visibility degrade's trail reads (2026-12-16): each scope's rows decode to
    // grouped trails, or `None` when the statement was dropped or a cell was not text --
    // and `None` drops only that scope's exclusion (fail-open to today's shown set, never
    // a failed recall). Day/kind decoding keeps `memory_strength`'s skip-the-unreadable
    // discipline, the same one explicit recall's scores use.
    let decode_trails = |step: Option<usize>| {
        let rows = step
            .and_then(|at| results.get(at))
            .and_then(|result| result.as_ref().ok())
            .map(|stmt| &stmt.rows)?;
        let raw: Option<Vec<(String, String, String)>> = rows
            .iter()
            .map(|row| match (row.first(), row.get(1), row.get(2)) {
                (Some(Cell::Text(entry)), Some(Cell::Text(day)), Some(Cell::Text(kind))) => {
                    Some((entry.clone(), day.clone(), kind.clone()))
                }
                _ => None,
            })
            .collect();
        raw.map(|raw| trails_by_entry(&raw))
    };
    // #37 (2026-12-18): SessionStart excludes a short_term_expired entry whose last activity
    // (recorded_at, promote/restore, hit/use trail) is 7 days old or more — usually the
    // moment it expires — while wake and explicit recall keep the 60-day window below.
    let stale_ids = decode_trails(use_step).and_then(|trails| {
        lifecycle.as_ref().map(|view| {
            long_quiet_expired_ids(
                &ledger.entries,
                view,
                &trails,
                now_ns,
                crate::memory_tiers::SHORT_TERM_NS,
            )
        })
    });
    let global_trails = decode_trails(global_use_step);
    let (recall, omitted) =
        memory::recall_ledger_for_hook_stale(&top, &ledger, lifecycle.as_ref(), stale_ids.as_ref());
    let briefs = note_rows
        .iter()
        .map(|row| {
            let text = |i| match row.get(i) {
                Some(Cell::Text(s)) => Ok(s.clone()),
                _ => Err(ErrorKind::Sql),
            };
            let host = match row.get(2) {
                Some(Cell::Text(s)) => Some(s.clone()),
                Some(Cell::Null) => None,
                _ => return Err(ErrorKind::Sql),
            };
            Ok(notes_upload::NoteBrief {
                note_id: text(0)?,
                machine: text(1)?,
                host,
                file_name: text(3)?,
                updated_at: text(4)?,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    // An undecodable question row drops the block (recorded as `questions: dropped`) rather
    // than the ledger: the questions are optional, the ledger is not. The fold runs on the
    // caller's `now_ns`, the same instant the renderer will be handed.
    let fold_questions = |rows: &[Vec<Cell>]| {
        let events = rows
            .iter()
            .map(|row| match row.first() {
                Some(Cell::Text(body)) => crate::question::parse_event(body).ok(),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some(crate::question::fold(events, now_ns, crate::question_store::stale_days()).questions)
    };
    let questions = question_rows.and_then(fold_questions);
    let questions_all = all_questions_step
        .and_then(|at| results.get(at))
        .and_then(|result| result.as_ref().ok())
        .and_then(|stmt| fold_questions(&stmt.rows))
        .map(|all| open_questions(&all));
    // An undecodable reminder row drops the reminders the same way, never the ledger.
    let reminders = reminder_rows.and_then(|rows| {
        let events = rows
            .iter()
            .map(|row| match row.first() {
                Some(Cell::Text(body)) => crate::remind::parse_event(body).ok(),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some(crate::remind::fold(events, now_ns).reminders)
    });
    let afk = afk_step
        .and_then(|at| results.get(at))
        .and_then(|r| r.as_ref().ok())
        .map_or(crate::afk::PresenceRead::Dropped, |r| {
            crate::afk::PresenceRead::from_rows(&r.rows, now_ns)
        });
    // Globals are optional like lifecycle: an SQL failure, a non-text cell or a body that
    // does not decode drops the global block alone (`None`) -- never a `ledger_invalid`,
    // which exists to protect trust in this project's answer (#20 §4.2). A dropped global
    // lifecycle statement drops only its labels: the block renders unlifecycle'd.
    let globals = globals_step
        .and_then(|at| results.get(at))
        .and_then(|result| result.as_ref().ok())
        .and_then(|stmt| {
            let bodies = stmt
                .rows
                .iter()
                .map(|row| match row.first() {
                    Some(Cell::Text(body)) => Some(body.clone()),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            let bodies = merge_bodies(bodies).ok()?;
            let ledger = ledger_from_bodies(bodies, Scope::Whole).ok()?;
            let lifecycle = globals_lifecycle_step
                .and_then(|at| results.get(at))
                .and_then(|result| result.as_ref().ok())
                .map(|stmt| {
                    let read = lifecycle_rows(stmt.rows.clone());
                    crate::memory_lifecycle::fold(
                        &ledger,
                        read.events,
                        read.unreadable,
                        now_ns,
                        None,
                    )
                });
            let global_stale = global_trails.as_ref().and_then(|trails| {
                lifecycle.as_ref().map(|view| {
                    long_quiet_expired_ids(
                        &ledger.entries,
                        view,
                        trails,
                        now_ns,
                        crate::memory_tiers::SHORT_TERM_NS,
                    )
                })
            });
            let (recall, omitted) = memory::recall_ledger_for_hook_stale(
                &top,
                &ledger,
                lifecycle.as_ref(),
                global_stale.as_ref(),
            );
            Some(SessionGlobals {
                recall,
                omitted,
                ledger,
                lifecycle,
            })
        });
    Ok(SessionRecall {
        afk,
        recall,
        ledger,
        omitted,
        notes: briefs,
        notes_total: total,
        questions,
        reminders,
        reminders_full_scope: !retried_alias,
        questions_all,
        lifecycle,
        lifecycle_full_scope: !retried_alias,
        globals,
    })
}

/// What `hook-recall` leaves on disk for the prompt hook once its output is written; every
/// error is ignored, because a lost write costs one repeated or missed reminder at most.
///
/// - The snapshot is written only from a successful read whose reminders were read over the
///   full alias component (`reminders_full_scope`); a failed, dropped or alias-retry read
///   writes nothing.
/// - A session start (`session_start`) with a `session_id` replaces the shown set with
///   `printed` -- the keys of the reminder lines the recall printed, empty when it printed
///   none or failed (`session` is `None`) -- so the next prompt re-shows from the snapshot.
pub fn persist_recall_reminders(
    dir: &Path,
    project: Option<&str>,
    session_id: Option<&str>,
    session_start: bool,
    session: Option<&SessionRecall>,
    printed: &[crate::remind_snapshot::ShownKey],
    read_at_ns: i128,
) {
    if let Some(session) = session {
        session.afk.persist(dir, read_at_ns);
    }
    if let (Some(project), Some(session)) = (project, session) {
        // Under the unaliased retry the questions are one project of the component: not "here".
        let here = session
            .questions
            .as_deref()
            .filter(|_| session.reminders_full_scope)
            .map(open_questions);
        crate::afk_local::write_counts(dir, project, here, session.questions_all, read_at_ns);
    }

    if let (Some(project), Some(session)) = (project, session) {
        if let (Some(reminders), true) = (&session.reminders, session.reminders_full_scope) {
            let snapshot = crate::remind_snapshot::Snapshot::new(
                project,
                read_at_ns,
                crate::remind_snapshot::snapshot_events(reminders),
            );
            let _ = crate::remind_snapshot::write_snapshot(dir, &snapshot);
        }
    }
    if let (true, Some(id)) = (session_start, session_id) {
        let keys = if session.is_some() { printed } else { &[] };
        let _ = crate::remind_snapshot::replace_shown(dir, id, keys);
    }
}

fn notes_machine() -> Value {
    json!({"id":usage::machine_id(),"source":usage::machine_id_source()})
}

fn claude_home() -> Result<PathBuf, String> {
    crate::measure::claude_projects_dir()
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "Claude projects directory has no parent".to_string())
}

pub fn notes_opt_in(root: &Path, opt_in: bool) -> Result<Value, String> {
    let project = project_from_git_origin(root)?;
    let path = notes_upload::opt_in_path();
    let mut projects = notes_upload::read_opt_in(&path)?;
    if opt_in {
        projects.insert(project.clone());
    } else {
        projects.remove(&project);
    }
    notes_upload::write_opt_in(&path, &projects)?;
    let mut result = json!({"status":if opt_in {"opted_in"} else {"opted_out"},"project":project,"opt_in_file":path});
    if !opt_in {
        result["remote_rows"] = json!("kept");
    }
    Ok(result)
}

pub fn notes_status() -> Result<Value, String> {
    let opted_in = notes_upload::read_opt_in(&notes_upload::opt_in_path())?;
    let state = config()
        .ok()
        .and_then(|config| load_notes_state(&notes_state_path(), &config, usage::machine_id()));
    Ok(
        json!({"opted_in":opted_in,"memory_configured":config().is_ok(),"claude_home":claude_home()?,"machine":notes_machine(),
            "tombstones_unknown":state.as_ref().is_none_or(|s| s.tombstones_unknown),
            "uploaded_notes":state.as_ref().map_or(0, |s| s.notes.len())}),
    )
}

fn notes_now() -> Result<String, String> {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64;
    let (year, month, day) = usage::civil_from_unix_days(seconds.div_euclid(86_400));
    let hour = seconds.rem_euclid(86_400) / 3_600;
    let minute = seconds.rem_euclid(3_600) / 60;
    let second = seconds.rem_euclid(60);
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

const NOTES_HARNESS: &str = "claude-code";
const NOTES_EXISTING: &str = "SELECT project, source_dir, file_name, sha256, deleted FROM harness_notes WHERE machine = ? AND harness = ?";
const NOTES_UPSERT: &str = "INSERT INTO harness_notes (project, machine, harness, source_dir, file_name, note_id, sha256, title, description, kind, body, deleted, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?) ON CONFLICT(project, machine, harness, source_dir, file_name) DO UPDATE SET note_id=excluded.note_id, sha256=excluded.sha256, title=excluded.title, description=excluded.description, kind=excluded.kind, body=excluded.body, deleted=0, updated_at=excluded.updated_at";
const NOTES_TOMBSTONE: &str = "UPDATE harness_notes SET deleted=1, body='', title=NULL, description=NULL, kind=NULL, updated_at=? WHERE project=? AND machine=? AND harness=? AND source_dir=? AND file_name=? AND sha256=?";
const NOTES_HOST: &str = "INSERT INTO harness_machines (machine, host, updated_at) VALUES (?, ?, ?) ON CONFLICT(machine) DO UPDATE SET host=excluded.host, updated_at=excluded.updated_at WHERE host<>excluded.host";
const NOTES_LIST: &str = "SELECT n.project, n.machine, n.harness, n.source_dir, n.file_name, n.note_id, n.sha256, n.title, n.description, n.kind, n.updated_at, m.host FROM harness_notes n LEFT JOIN harness_machines m ON m.machine=n.machine WHERE n.project=? AND n.deleted=0 ORDER BY n.updated_at DESC, n.machine, n.harness, n.source_dir, n.file_name";
const NOTES_SHOW: &str = "SELECT n.project, n.machine, n.harness, n.source_dir, n.file_name, n.note_id, n.sha256, n.title, n.description, n.kind, n.updated_at, m.host, n.body FROM harness_notes n LEFT JOIN harness_machines m ON m.machine=n.machine WHERE n.note_id=? AND n.deleted=0";

#[derive(Clone, Debug, Deserialize, Serialize)]
struct UploadedNote {
    project: String,
    harness: String,
    source_dir: String,
    file_name: String,
    sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct NotesUploaded {
    version: u8,
    database: String,
    machine: String,
    host: String,
    tombstones_unknown: bool,
    notes: Vec<UploadedNote>,
}

impl NotesUploaded {
    fn empty(config: &Config, machine: &str) -> Self {
        Self {
            version: 1,
            database: crate::measure_store::database_identity(&config.url),
            machine: machine.into(),
            host: String::new(),
            tombstones_unknown: false,
            notes: Vec::new(),
        }
    }
    fn existing(&self) -> Vec<notes_upload::ExistingRow> {
        self.notes
            .iter()
            .map(|n| notes_upload::ExistingRow {
                project: n.project.clone(),
                source_dir: n.source_dir.clone(),
                file_name: n.file_name.clone(),
                sha256: n.sha256.clone(),
                deleted: false,
            })
            .collect()
    }
    fn remove(&mut self, project: &str, source_dir: &str, file_name: &str) {
        self.notes.retain(|n| {
            n.project != project
                || n.source_dir != source_dir
                || n.file_name != file_name
                || n.harness != NOTES_HARNESS
        });
    }
}

fn notes_state_path() -> PathBuf {
    crate::data_dir::data_dir().join("notes-uploaded.json")
}

fn load_notes_state(path: &Path, config: &Config, machine: &str) -> Option<NotesUploaded> {
    if fs::symlink_metadata(path).ok()?.file_type().is_symlink() {
        return None;
    }
    let body = fs::read_to_string(path).ok()?;
    let state: NotesUploaded = serde_json::from_str(&body).ok()?;
    (state.version == 1
        && state.database == crate::measure_store::database_identity(&config.url)
        && state.machine == machine)
        .then_some(state)
}

fn save_notes_state(path: &Path, state: &NotesUploaded) -> Result<(), String> {
    let body = serde_json::to_string(state).map_err(|e| e.to_string())?;
    write_private_bytes(path, body.as_bytes(), "notes upload state")
}

fn write_private_bytes(path: &Path, body: &[u8], label: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("{label} must not be a symlink"));
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos();
        let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), stamp));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        file.write_all(body).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    crate::data_dir::write_atomic(path, &String::from_utf8_lossy(body))
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn notes_db(config: &Config) -> Result<RemoteDb, String> {
    let timeout = Duration::from_millis(crate::collect::CollectConfig::from_env().net_timeout_ms);
    RemoteDb::new(
        &config.url,
        &config.token,
        Box::new(UreqTransport { timeout }),
    )
    .map_err(|e| e.to_string())
}

/// The notes tables and indexes. They ride at the front of the first transaction of a run that
/// writes, so a run with nothing to write sends nothing, and a database recreated at the same URL
/// gets its tables back on the next write instead of being remembered as initialized.
const NOTES_SCHEMA: [&str; 6] = [
    notes_upload::CREATE_TABLE,
    notes_upload::CREATE_MACHINES,
    notes_upload::CREATE_INDEX,
    notes_upload::CREATE_MACHINE_INDEX,
    notes_upload::CREATE_ID_INDEX,
    notes_upload::CREATE_PROJECT_TIME_INDEX,
];

/// Read this machine's own rows. An upload creates the table first, because a database with no
/// notes table holds no rows to recover and must not leave `tombstones_unknown` set; a dry run
/// writes nothing, so it reads only.
fn remote_existing(
    db: &RemoteDb,
    machine: &str,
    create: bool,
) -> Result<Vec<notes_upload::ExistingRow>, ErrorKind> {
    let select = Stmt::new(
        NOTES_EXISTING,
        vec![Cell::Text(machine.into()), Cell::Text(NOTES_HARNESS.into())],
    );
    let mut stmts = Vec::new();
    if create {
        stmts.push(Stmt::new(notes_upload::CREATE_TABLE, vec![]));
    }
    stmts.push(select);
    let rows = db
        .pipeline(&stmts)
        .map_err(|e| e.kind)?
        .pop()
        .ok_or(ErrorKind::Sql)?
        .rows;
    rows.iter()
        .map(|r| {
            let string = |i| match r.get(i) {
                Some(Cell::Text(s)) => Ok(s.clone()),
                _ => Err(ErrorKind::Sql),
            };
            Ok(notes_upload::ExistingRow {
                project: string(0)?,
                source_dir: string(1)?,
                file_name: string(2)?,
                sha256: string(3)?,
                deleted: match r.get(4) {
                    Some(Cell::Int(n)) => *n != 0,
                    _ => return Err(ErrorKind::Sql),
                },
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn notes_upload_output(
    plan: notes_upload::Plan,
    complete: bool,
    dry_run: bool,
    verbose: bool,
    planned_from: &str,
    host_written: bool,
    tombstone_skipped: usize,
    state: &str,
    tombstones_unknown: bool,
    read_error: Option<ErrorKind>,
) -> Value {
    let counts = &plan.counts;
    let mut result = json!({
        "dry_run":dry_run,
        "counts":{"scanned":counts.scanned,"upload":counts.upload,"unresolved":counts.unresolved,
            "not_opted_in":counts.not_opted_in,"skipped_size":counts.skipped_size,
            "skipped_other":counts.skipped_other,"skipped_secret":counts.skipped_secret,
            "unchanged":counts.unchanged,"upserts":counts.upserts,"tombstones":counts.tombstones},
        "listing":if dry_run || verbose {plan.listing.lines().map(str::to_owned).collect::<Vec<_>>()} else {Vec::new()},
        "complete":complete,"uploaded":!dry_run,"machine":notes_machine(),
        "host_written":host_written,"tombstone_skipped":tombstone_skipped,
        "state":state,"tombstones_unknown":tombstones_unknown
    });
    if dry_run {
        result["planned_from"] = json!(planned_from);
        if let Some(kind) = read_error {
            result["remote"] = json!(kind.as_str());
        }
    }
    if let Some(kind) = read_error {
        result["rebuild_read_error"] = json!(kind.as_str());
    }
    if !complete {
        result["tombstones_suppressed"] = json!("incomplete_scan");
    }
    result
}

pub fn notes_upload(dry_run: bool, verbose: bool, lock_wait: Duration) -> Result<Value, String> {
    // The whole scan and eligibility screen run before any store lock or network operation.
    let report = notes::scan(&claude_home()?);
    let opted_in = notes_upload::read_opt_in(&notes_upload::opt_in_path())?;
    let prepared = notes_upload::prepare(&report, Path::new("/"), &opted_in, notes::project_for);
    if dry_run && !config_path().exists() {
        let plan = notes_upload::plan(&prepared, &[]);
        let mut result = notes_upload_output(
            plan,
            report.complete,
            true,
            verbose,
            "none",
            false,
            0,
            "rebuilt",
            true,
            None,
        );
        result["remote"] = json!("not_configured");
        return Ok(result);
    }
    with_notes_lock(lock_wait, |config| {
        let db = notes_db(&config)?;
        // An old replica directory means an older cort on this machine may still write these rows
        // through the replica without updating the state file, so the state cannot be trusted alone
        // until §8.4 removes that directory.
        let legacy_replica = old_lock_dir(&crate::data_dir::data_dir(), SUBDIR, &config).is_dir();
        notes_upload_with(
            &prepared,
            report.complete,
            dry_run,
            verbose,
            &config.url,
            usage::machine_id(),
            &crate::measure::host_name(),
            &db,
            &notes_state_path(),
            legacy_replica,
        )
    })
}

/// Test seam: the scan and transport are supplied without touching a real memory directory.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn notes_upload_with(
    prepared: &notes_upload::Prepared,
    complete: bool,
    dry_run: bool,
    verbose: bool,
    url: &str,
    machine: &str,
    host: &str,
    db: &RemoteDb,
    state_path: &Path,
    force_rebuild: bool,
) -> Result<Value, String> {
    let config = Config {
        url: url.into(),
        token: String::new(),
    };
    let loaded = load_notes_state(state_path, &config, machine);
    let valid = loaded.is_some();
    let mut state = loaded.unwrap_or_else(|| NotesUploaded::empty(&config, machine));
    let mut read_error = None;
    let mut planned_from = "local_state";
    let mut state_label = "loaded";
    let existing = if valid && !state.tombstones_unknown && !force_rebuild {
        state.existing()
    } else {
        match remote_existing(db, machine, !dry_run) {
            Ok(rows) => {
                state.notes = rows
                    .iter()
                    .filter(|r| !r.deleted)
                    .map(|r| UploadedNote {
                        project: r.project.clone(),
                        harness: NOTES_HARNESS.into(),
                        source_dir: r.source_dir.clone(),
                        file_name: r.file_name.clone(),
                        sha256: r.sha256.clone(),
                    })
                    .collect();
                state.tombstones_unknown = false;
                planned_from = "remote";
                state_label = if force_rebuild && valid {
                    "rebuilt_legacy_replica"
                } else if valid {
                    "rebuilt_tombstones_unknown"
                } else {
                    "rebuilt"
                };
                rows
            }
            Err(kind) => {
                read_error = Some(kind);
                state.tombstones_unknown = true;
                planned_from = if valid { "local_state" } else { "none" };
                state_label = if valid { "loaded" } else { "rebuilt" };
                state.existing()
            }
        }
    };
    let plan = notes_upload::plan(prepared, &existing);
    if dry_run {
        return Ok(notes_upload_output(
            plan,
            complete,
            true,
            verbose,
            planned_from,
            false,
            0,
            state_label,
            state.tombstones_unknown,
            read_error,
        ));
    }
    let now = notes_now()?;
    let host = notes::sanitize(host, Some(64));
    let host_changed = state.host != host;
    let hashes: BTreeMap<_, _> = existing
        .iter()
        .map(|r| ((&r.project, &r.source_dir, &r.file_name), &r.sha256))
        .collect();
    enum Change<'a> {
        Upsert(&'a notes_upload::Upload),
        Tombstone(&'a notes_upload::Tombstone, String),
    }
    let mut changes: Vec<_> = plan.upserts.iter().map(Change::Upsert).collect();
    for tombstone in &plan.tombstones {
        let hash = hashes
            .get(&(
                &tombstone.project,
                &tombstone.source_dir,
                &tombstone.file_name,
            ))
            .ok_or_else(|| {
                format!(
                    "missing tombstone hash: {}/{}/{}",
                    tombstone.project, tombstone.source_dir, tombstone.file_name
                )
            })?;
        changes.push(Change::Tombstone(tombstone, (*hash).clone()));
    }
    let mut chunks: Vec<Vec<Change<'_>>> = Vec::new();
    let mut chunk = Vec::new();
    let mut bytes = 0usize;
    for change in changes {
        let size = match &change {
            Change::Upsert(n) => n.body.len(),
            Change::Tombstone(_, _) => 0,
        };
        let limit = if chunks.is_empty() {
            50 - NOTES_SCHEMA.len() - usize::from(host_changed)
        } else {
            50
        };
        if !chunk.is_empty() && (chunk.len() == limit || bytes + size > 256 * 1024) {
            chunks.push(std::mem::take(&mut chunk));
            bytes = 0;
        }
        bytes += size;
        chunk.push(change);
    }
    if !chunk.is_empty() {
        chunks.push(chunk);
    }
    if chunks.is_empty() && host_changed {
        chunks.push(Vec::new());
    }
    let mut host_written = false;
    let mut tombstone_skipped = 0;
    for (index, chunk) in chunks.iter().enumerate() {
        let mut stmts = Vec::new();
        if index == 0 {
            stmts.extend(NOTES_SCHEMA.iter().map(|sql| Stmt::new(*sql, vec![])));
        }
        if index == 0 && host_changed {
            stmts.push(Stmt::new(
                NOTES_HOST,
                vec![
                    Cell::Text(machine.into()),
                    Cell::Text(host.clone()),
                    Cell::Text(now.clone()),
                ],
            ));
        }
        for change in chunk {
            match change {
                Change::Upsert(n) => stmts.push(Stmt::new(
                    NOTES_UPSERT,
                    vec![
                        Cell::Text(n.project.clone()),
                        Cell::Text(machine.into()),
                        Cell::Text(NOTES_HARNESS.into()),
                        Cell::Text(n.source_dir.clone()),
                        Cell::Text(n.file_name.clone()),
                        Cell::Text(notes_upload::note_id(
                            &n.project,
                            machine,
                            NOTES_HARNESS,
                            &n.source_dir,
                            &n.file_name,
                        )),
                        Cell::Text(n.sha256.clone()),
                        opt_cell(&n.title),
                        opt_cell(&n.description),
                        opt_cell(&n.kind),
                        Cell::Text(n.body.clone()),
                        Cell::Text(now.clone()),
                    ],
                )),
                Change::Tombstone(t, hash) => stmts.push(Stmt::new(
                    NOTES_TOMBSTONE,
                    vec![
                        Cell::Text(now.clone()),
                        Cell::Text(t.project.clone()),
                        Cell::Text(machine.into()),
                        Cell::Text(NOTES_HARNESS.into()),
                        Cell::Text(t.source_dir.clone()),
                        Cell::Text(t.file_name.clone()),
                        Cell::Text(hash.clone()),
                    ],
                )),
            }
        }
        let results = db
            .transaction(&stmts)
            .map_err(|e| format!("remote: {}", e.kind.as_str()))?;
        let schema = if index == 0 { NOTES_SCHEMA.len() } else { 0 };
        let offset = schema + usize::from(index == 0 && host_changed);
        if index == 0 && host_changed {
            host_written = results[schema].affected_row_count == 1;
            state.host = host.clone();
        }
        for (change, result) in chunk.iter().zip(results.iter().skip(offset)) {
            match change {
                Change::Upsert(n) => {
                    if result.affected_row_count != 1 {
                        return Err(format!(
                            "upsert affected 0 rows: {}/{}/{}",
                            n.project, n.source_dir, n.file_name
                        ));
                    }
                    state.remove(&n.project, &n.source_dir, &n.file_name);
                    state.notes.push(UploadedNote {
                        project: n.project.clone(),
                        harness: NOTES_HARNESS.into(),
                        source_dir: n.source_dir.clone(),
                        file_name: n.file_name.clone(),
                        sha256: n.sha256.clone(),
                    });
                }
                Change::Tombstone(t, _) => {
                    // The remote row holds other content or is gone: not ours to bury.
                    if result.affected_row_count == 0 {
                        tombstone_skipped += 1;
                    }
                    state.remove(&t.project, &t.source_dir, &t.file_name);
                }
            }
        }
        save_notes_state(state_path, &state)?;
    }
    if chunks.is_empty() {
        save_notes_state(state_path, &state)?;
    }
    Ok(notes_upload_output(
        plan,
        complete,
        false,
        verbose,
        planned_from,
        host_written,
        tombstone_skipped,
        state_label,
        state.tombstones_unknown,
        read_error,
    ))
}

fn opt_cell(value: &Option<String>) -> Cell {
    value.as_ref().map_or(Cell::Null, |s| Cell::Text(s.clone()))
}

fn notes_read_db() -> Result<RemoteDb, LedgerError> {
    let config = config().map_err(LedgerError::Message)?;
    notes_db(&config).map_err(LedgerError::Message)
}

fn remote_text(row: &[Cell], index: usize) -> Result<String, LedgerError> {
    match row.get(index) {
        Some(Cell::Text(s)) => Ok(s.clone()),
        _ => Err(LedgerError::Message("invalid remote notes row".into())),
    }
}

fn remote_optional(row: &[Cell], index: usize) -> Result<Option<String>, LedgerError> {
    match row.get(index) {
        Some(Cell::Text(s)) => Ok(Some(s.clone())),
        Some(Cell::Null) => Ok(None),
        _ => Err(LedgerError::Message("invalid remote notes row".into())),
    }
}

pub fn notes_list(root: &Path) -> Result<Value, LedgerError> {
    let project = project_from_git_origin(root).map_err(LedgerError::Message)?;
    let db = notes_read_db()?;
    notes_list_with(&db, &project)
}

#[doc(hidden)]
pub fn notes_list_with(db: &RemoteDb, project: &str) -> Result<Value, LedgerError> {
    let result = db
        .execute(NOTES_LIST, vec![Cell::Text(project.into())])
        .map_err(|e| LedgerError::Remote(e.kind))?;
    let rows: Result<Vec<_>, LedgerError> = result.rows.iter().map(|row| {
        let machine = remote_text(row, 1)?;
        Ok(json!({"note_id":remote_text(row,5)?,"machine":machine,"host":remote_optional(row,11)?,
            "this_machine":machine==usage::machine_id(),"file_name":remote_text(row,4)?,
            "title":remote_optional(row,7)?,"description":remote_optional(row,8)?,
            "kind":remote_optional(row,9)?,"updated_at":remote_text(row,10)?}))
    }).collect();
    Ok(
        json!({"rows":rows?,"reading":"harness memory from other machines' agents, uploaded unreviewed; not checked against source"}),
    )
}

pub fn notes_show(note_id: &str) -> Result<Value, LedgerError> {
    let db = notes_read_db()?;
    notes_show_with(&db, note_id)
}

#[doc(hidden)]
pub fn notes_show_with(db: &RemoteDb, note_id: &str) -> Result<Value, LedgerError> {
    let result = db
        .execute(NOTES_SHOW, vec![Cell::Text(note_id.into())])
        .map_err(|e| LedgerError::Remote(e.kind))?;
    if result.rows.len() > 1 {
        return Err(LedgerError::Message(format!(
            "note id {note_id} matches more than one note"
        )));
    }
    let row = result
        .rows
        .first()
        .ok_or_else(|| LedgerError::Message(format!("unknown note id: {note_id}")))?;
    let body: String = remote_text(row, 12)?
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    Ok(
        json!({"note_id":remote_text(row,5)?,"project":remote_text(row,0)?,
        "machine":remote_text(row,1)?,"host":remote_optional(row,11)?,
        "harness":remote_text(row,2)?,"source_dir":remote_text(row,3)?,
        "file_name":remote_text(row,4)?,"title":remote_optional(row,7)?,
        "description":remote_optional(row,8)?,"kind":remote_optional(row,9)?,
        "updated_at":remote_text(row,10)?,"body":body}),
    )
}

/// Whether two stored bodies describe the same claim. A client that predates the machine stamp
/// drops it when it re-serializes a row, so the same id can legitimately arrive with and without
/// it. Only that absence is forgiven: two stamps that are both present must agree, and everything
/// else must match exactly.
fn same_claim(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    const STAMP: [&str; 2] = ["recorded_machine", "recorded_machine_source"];
    let parse = |body: &str| serde_json::from_str::<serde_json::Value>(body).ok();
    let (Some(mut x), Some(mut y)) = (parse(a), parse(b)) else {
        return false;
    };
    let (Some(x), Some(y)) = (x.as_object_mut(), y.as_object_mut()) else {
        return false;
    };
    for field in STAMP {
        match (x.remove(field), y.remove(field)) {
            (Some(p), Some(q)) if p != q => return false,
            _ => {}
        }
    }
    x == y
}

pub fn notes_lock_wait() -> Duration {
    std::env::var("CORT_MEMORY_LOCK_WAIT_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|seconds| *seconds > 0.0)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .unwrap_or(Duration::from_secs(30))
}

fn with_notes_lock<T>(
    wait: Duration,
    action: impl FnOnce(Config) -> Result<T, String>,
) -> Result<T, String> {
    let config = config()?;
    let _lock =
        lock_in_within(SUBDIR, &config, "memory.lock", wait).map_err(|error| match error {
            LockWait::TimedOut => format!("memory.lock busy after {wait:?}"),
            LockWait::Failed(message) => message,
        })?;
    action(config)
}
/// Hold the lock under `locks/`, plus its old location while that directory exists.
pub(crate) struct StoreLock {
    _old: Option<fs::File>,
    _new: fs::File,
}

fn old_lock_dir(base: &Path, subdir: &str, config: &Config) -> PathBuf {
    base.join(subdir).join(digest(&config.url))
}

pub(crate) fn lock_dir(subdir: &str, config: &Config) -> PathBuf {
    lock_dir_in(&crate::data_dir::data_dir(), subdir, config)
}

fn lock_dir_in(base: &Path, subdir: &str, config: &Config) -> PathBuf {
    base.join("locks").join(subdir).join(digest(&config.url))
}

fn open_lock(path: &Path) -> Result<fs::File, String> {
    fs::create_dir_all(path.parent().ok_or("lock path has no parent")?)
        .map_err(|e| e.to_string())?;
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|e| e.to_string())
}

fn open_old_lock(path: &Path) -> Result<fs::File, String> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|e| e.to_string())
}

pub(crate) fn lock_in(subdir: &str, config: &Config, name: &str) -> Result<StoreLock, String> {
    lock_in_at(&crate::data_dir::data_dir(), subdir, config, name)
}

fn lock_in_at(base: &Path, subdir: &str, config: &Config, name: &str) -> Result<StoreLock, String> {
    let old_dir = old_lock_dir(base, subdir, config);
    let old = if old_dir.is_dir() {
        let file = open_old_lock(&old_dir.join(name))?;
        file.lock().map_err(|e| e.to_string())?;
        Some(file)
    } else {
        None
    };
    let new = open_lock(&lock_dir_in(base, subdir, config).join(name))?;
    new.lock().map_err(|e| e.to_string())?;
    Ok(StoreLock {
        _old: old,
        _new: new,
    })
}

#[derive(Debug)]
pub(crate) enum LockWait {
    TimedOut,
    Failed(String),
}

/// Take the same lock as `lock_in`, giving up after `wait` if another holder keeps it.
pub(crate) fn lock_in_within(
    subdir: &str,
    config: &Config,
    name: &str,
    wait: Duration,
) -> Result<StoreLock, LockWait> {
    lock_in_within_at(&crate::data_dir::data_dir(), subdir, config, name, wait)
}

fn lock_in_within_at(
    base: &Path,
    subdir: &str,
    config: &Config,
    name: &str,
    wait: Duration,
) -> Result<StoreLock, LockWait> {
    let start = Instant::now();
    let acquire = |file: fs::File| -> Result<fs::File, LockWait> {
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(fs::TryLockError::WouldBlock) if start.elapsed() >= wait => {
                    return Err(LockWait::TimedOut)
                }
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(e)) => return Err(LockWait::Failed(e.to_string())),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let old_dir = old_lock_dir(base, subdir, config);
    let old = if old_dir.is_dir() {
        Some(acquire(
            open_old_lock(&old_dir.join(name)).map_err(LockWait::Failed)?,
        )?)
    } else {
        None
    };
    let new = acquire(
        open_lock(&lock_dir_in(base, subdir, config).join(name)).map_err(LockWait::Failed)?,
    )?;
    Ok(StoreLock {
        _old: old,
        _new: new,
    })
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn lock_transition_uses_new_path_and_holds_existing_old_path() {
        let data = tempfile::tempdir().unwrap();
        let base = data.path();
        let config = Config {
            url: "libsql://lock.invalid".into(),
            token: "test".into(),
        };
        let old_dir = old_lock_dir(base, "turso-measure", &config);
        let new_path = lock_dir_in(base, "turso-measure", &config).join("measure.lock");
        let guard = lock_in_at(base, "turso-measure", &config, "measure.lock").unwrap();
        assert!(new_path.exists());
        assert!(!old_dir.exists());
        drop(guard);

        fs::create_dir_all(&old_dir).unwrap();
        let guard = lock_in_at(base, "turso-measure", &config, "measure.lock").unwrap();
        let old = open_old_lock(&old_dir.join("measure.lock")).unwrap();
        let new = open_lock(&new_path).unwrap();
        assert!(matches!(old.try_lock(), Err(fs::TryLockError::WouldBlock)));
        assert!(matches!(new.try_lock(), Err(fs::TryLockError::WouldBlock)));
        drop(guard);
        // Released means retakable within a bound, not on the first try: a sibling test in this
        // binary that spawns a child forks with the just-dropped descriptors, and the flock stays
        // held until that child execs (same window as tests/upgrade.rs's release check).
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        for file in [&old, &new] {
            while let Err(error) = file.try_lock() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "release must free the lock: {error:?}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(matches!(
            lock_in_within_at(
                base,
                "turso-measure",
                &config,
                "measure.lock",
                Duration::from_millis(0)
            ),
            Err(LockWait::TimedOut)
        ));
    }
}

pub fn recall(root: &Path, query: &str) -> Result<MemoryRecall, LedgerError> {
    recall_all(root, query, false)
}

/// `recall`, optionally keeping the entries a lifecycle fold hides (`cort memory recall --all`).
pub fn recall_all(
    root: &Path,
    query: &str,
    include_hidden: bool,
) -> Result<MemoryRecall, LedgerError> {
    let ledger = Ledger::open()?;
    recall_all_with(root, query, &ledger, include_hidden)
}

pub fn recall_with(root: &Path, query: &str, ledger: &Ledger) -> Result<MemoryRecall, LedgerError> {
    recall_all_with(root, query, ledger, false)
}

/// Strength scores for explicit-recall ordering (2c §4.2 as amended 2026-12-15, owner
/// reversal of D4): scores over `ids`' use rows, read bounded exactly as `list` reads them
/// (`Ledger::read_use_rows`, entry-IN chunks over the candidate ids only — never a use-table
/// scan) and computed by the one pure owner, `memory_strength`. A failed read degrades to an
/// empty map — every candidate scores 0 and the ordering is today's, byte for byte — because
/// recall must never fail on its score read (the §3 posture in its ordering form). An entry
/// with no use rows is simply absent and reads as 0 at the sort site.
fn strength_scores(ledger: &Ledger, ids: &[String], now_ns: i128) -> HashMap<String, f64> {
    let Ok(raw) = ledger.read_use_rows(ids) else {
        return HashMap::new();
    };
    let refs: Vec<crate::memory_strength::UseRow<'_>> = raw
        .iter()
        .map(|(entry, day, kind)| crate::memory_strength::UseRow { entry, day, kind })
        .collect();
    crate::memory_strength::score_entries(&refs, now_ns)
        .by_entry
        .into_iter()
        .map(|(entry, scored)| (entry, scored.score))
        .collect()
}

/// Group decoded trails by entry from raw `(entry, day, kind)` text triples: the one
/// decoding every trail consumer here shares (`memory_strength` owns the arithmetic).
fn trails_by_entry(
    raw: &[(String, String, String)],
) -> HashMap<String, Vec<crate::memory_strength::DecodedUse>> {
    let refs: Vec<crate::memory_strength::UseRow<'_>> = raw
        .iter()
        .map(|(entry, day, kind)| crate::memory_strength::UseRow { entry, day, kind })
        .collect();
    let (decoded, _) = crate::memory_strength::decode_use_rows(&refs);
    let mut trails: HashMap<String, Vec<crate::memory_strength::DecodedUse>> = HashMap::new();
    for row in decoded {
        trails.entry(row.entry.clone()).or_default().push(row);
    }
    trails
}

/// The quiet-expired ids among `entries` (visibility degrade, 2026-12-16; window a
/// parameter since #37, 2026-12-18): entries whose fold state is `short_term_expired` and
/// whose `last_activity` — recorded_at, promote/restore fold activity and the hit/use
/// trail, the one `memory_strength` definition — is `window_ns` old. SessionStart passes
/// `SHORT_TERM_NS` (7 days, #37); wake, explicit recall and the evals replay keep
/// `FORGETTING_NS` (60 days, the long-quiet behaviour unchanged). A disabled view carries
/// no states, hence no ids. Pure over its inputs; the trail read's failure posture is the
/// caller's.
fn long_quiet_expired_ids(
    entries: &[memory::MemoryEntry],
    view: &crate::memory_lifecycle::LifecycleView,
    trails: &HashMap<String, Vec<crate::memory_strength::DecodedUse>>,
    now_ns: i128,
    window_ns: i128,
) -> std::collections::HashSet<String> {
    let empty: &[crate::memory_strength::DecodedUse] = &[];
    entries
        .iter()
        .filter(|entry| {
            view.entries.get(&entry.id).is_some_and(|state| {
                crate::memory_strength::is_quiet_expired_entry(
                    entry,
                    state,
                    trails.get(&entry.id).map_or(empty, Vec::as_slice),
                    now_ns,
                    window_ns,
                )
            })
        })
        .map(|entry| entry.id.clone())
        .collect()
}

/// The day bound every *validity-only* trail read carries (visibility degrade review,
/// 2026-12-16): rows on or after `utc_date(now - W - 1d)`. A row older than the bound
/// pins to a midnight at least a day before `now - W`, so it can never raise a
/// `last_activity` inside the window — it cannot change any ≥W-quiet verdict — while the
/// 1-day cushion keeps every row that could veto (day within the last `W`) included.
/// Score reads never use it: scores sum decayed rows, so they keep the full history.
fn trail_bound_day(now_ns: i128) -> String {
    memory::utc_date(
        now_ns.saturating_sub(crate::memory_tiers::FORGETTING_NS + crate::memory_tiers::DAY_NS),
    )
}

/// Wake's mark-only stale set (visibility degrade review, 2026-12-16): computed without
/// provisioning and, in the common case, without any trail read at all. First the
/// fold-only screen — `last_activity` with an empty trail can only move *later* once
/// trail rows join, so fold-last inside `W` already proves the entry cannot be
/// long-quiet, and no candidate at all means no read. Only screened ids are then read
/// for, through the non-provisioning recent-trail read (`read_recent_use_rows`); a
/// failed read degrades to unmarked — the SessionStart fail-open posture — rather than
/// marking on fold activity alone.
fn wake_stale_ids(
    ledger: &Ledger,
    entries: &[memory::MemoryEntry],
    view: &crate::memory_lifecycle::LifecycleView,
    now_ns: i128,
) -> std::collections::HashSet<String> {
    let screened = long_quiet_expired_ids(
        entries,
        view,
        &HashMap::new(),
        now_ns,
        crate::memory_tiers::FORGETTING_NS,
    );
    if screened.is_empty() {
        return screened;
    }
    let ids: Vec<String> = screened.iter().cloned().collect();
    let Ok(raw) = ledger.read_recent_use_rows(&ids, &trail_bound_day(now_ns)) else {
        return std::collections::HashSet::new();
    };
    let trails = trails_by_entry(&raw);
    long_quiet_expired_ids(
        entries,
        view,
        &trails,
        now_ns,
        crate::memory_tiers::FORGETTING_NS,
    )
}

/// Scores and the long-quiet-expired id set over `entries` from ONE bounded trail read
/// (`read_use_rows` over the candidate ids, as `strength_scores`): explicit recall's two
/// orderings (score desc, then stale demotion above it) must be computed from the same
/// decoded trail. A failed read degrades to today's order exactly as `strength_scores`
/// does — no scores, no stale ids, no demotion or marking.
fn strength_and_stale(
    ledger: &Ledger,
    entries: &[memory::MemoryEntry],
    view: &crate::memory_lifecycle::LifecycleView,
    now_ns: i128,
) -> (HashMap<String, f64>, std::collections::HashSet<String>) {
    let ids: Vec<String> = entries.iter().map(|entry| entry.id.clone()).collect();
    let Ok(raw) = ledger.read_use_rows(&ids) else {
        return (HashMap::new(), std::collections::HashSet::new());
    };
    let trails = trails_by_entry(&raw);
    let scores = trails
        .iter()
        .map(|(entry, trail)| {
            (
                entry.clone(),
                crate::memory_strength::strength(trail, now_ns).score,
            )
        })
        .collect();
    let stale = long_quiet_expired_ids(
        entries,
        view,
        &trails,
        now_ns,
        crate::memory_tiers::FORGETTING_NS,
    );
    (scores, stale)
}

/// `project_strength_scores` and the component's long-quiet-expired ids (visibility
/// degrade, 2026-12-16) from ONE component read and ONE trail read — the pair the evals
/// replay threads into both selectors, so the replay grades the shipped ordering
/// (score, then stale demotion) with no extra reads to account for. A failed component
/// or trail read degrades to empty scores and an empty stale set — today's order —
/// exactly as a failed score read does in shipped recall.
pub fn project_strength_and_stale(
    ledger: &Ledger,
    project: &str,
    now_ns: i128,
) -> (HashMap<String, f64>, std::collections::HashSet<String>) {
    let Ok((entries, rows)) = ledger.read_with_lifecycle(project) else {
        return (HashMap::new(), std::collections::HashSet::new());
    };
    let view = crate::memory_lifecycle::fold(&entries, rows.events, rows.unreadable, now_ns, None);
    let ids: Vec<String> = entries
        .entries
        .iter()
        .map(|entry| entry.id.clone())
        .collect();
    let Ok(raw) = ledger.read_use_rows(&ids) else {
        return (HashMap::new(), std::collections::HashSet::new());
    };
    let trails = trails_by_entry(&raw);
    let scores = trails
        .iter()
        .map(|(entry, trail)| {
            (
                entry.clone(),
                crate::memory_strength::strength(trail, now_ns).score,
            )
        })
        .collect();
    let stale = long_quiet_expired_ids(
        &entries.entries,
        &view,
        &trails,
        now_ns,
        crate::memory_tiers::FORGETTING_NS,
    );
    (scores, stale)
}

/// `strength_scores` over a whole project component's entries: the map the evals replay
/// threads into both selectors (`select_whole_scored_with` / `select_search_scored_with`) so a
/// replay grades the shipped ordering — the selector does no reading of its own, so its
/// trips/rows account stays the search's. A failed component read degrades to an empty map,
/// exactly as a failed score read does in shipped recall.
pub fn project_strength_scores(
    ledger: &Ledger,
    project: &str,
    now_ns: i128,
) -> HashMap<String, f64> {
    let Ok((data, _)) = ledger.read_with_lifecycle(project) else {
        return HashMap::new();
    };
    let ids: Vec<String> = data.entries.iter().map(|entry| entry.id.clone()).collect();
    strength_scores(ledger, &ids, now_ns)
}

/// The whole-ledger recall over the caller's project, with each hit's stored project beside
/// it (for the hit writer's keying). `recall_whole_with`'s body, factored for `recall_all_with`.
fn recall_whole_counted(
    root: &Path,
    query: &str,
    ledger: &Ledger,
    include_hidden: bool,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
) -> Result<(MemoryRecall, HashMap<String, String>, String), LedgerError> {
    let caller = project(root)?;
    let read = ledger.read_with_lifecycle_counted(&caller)?;
    let entries = read.ledger;
    let present = !entries.entries.is_empty();
    let unreadable = read.rows.unreadable;
    let now_ns = crate::remind_store::now_ns()?;
    let view = crate::memory_lifecycle::fold(&entries, read.rows.events, unreadable, now_ns, None);
    // §4.2 as amended 2026-12-15: explicit recall ranks by strength below the term-match keys;
    // candidates are this pool's entries (the whole read already holds them all).
    // Visibility degrade (2026-12-16): the same one trail read also names the
    // long-quiet-expired ids demoted within their tier below.
    let (scores, stale_ids) = strength_and_stale(ledger, &entries.entries, &view, now_ns);
    let mut recall = memory::recall_ledger_view_in_tags_scored(
        root,
        query,
        &entries,
        present,
        None,
        Some(&view),
        include_hidden,
        None,
        memory::Haystack::KeyClaim,
        tag_filters,
        Some(&scores),
        Some(&memory::StaleContext::demote(&stale_ids)),
        now_ns,
    );
    decorate_hits(&mut recall, &entries, &view);
    if unreadable > 0 {
        recall.lifecycle_unreadable = Some(unreadable);
        recall.lifecycle_hint = Some(memory::LIFECYCLE_UNREADABLE_HINT.to_string());
    }
    Ok((recall, read.projects, caller))
}

/// Folds the project's lifecycle events at the current time. On an enabled project hidden entries
/// are left out unless `include_hidden`; a project that never switched lifecycle on answers
/// exactly as before the lifecycle table existed. Reads only the rows the query can match, plus
/// the whole-ledger facts recall needs (`search_with`), and answers exactly as
/// `recall_whole_with` -- through `recall_whole_with` itself when the integrity screen finds a
/// suspect row.
///
/// Explicit recall also merges matching global-lessons hits beside the project hits (#20 §4.1):
/// a second, separately capped (5/query) selection over `GLOBAL_PROJECT`, appended labelled
/// after the project hits, which keep their order, `match` and conflicts unchanged. A global
/// selection that fails degrades to the project-only answer. The shared `recalled_with` below
/// stays single-scope — hook-wake's related-memory never merges and never emits.
pub fn recall_all_with(
    root: &Path,
    query: &str,
    ledger: &Ledger,
    include_hidden: bool,
) -> Result<MemoryRecall, LedgerError> {
    Ok(recall_all_internal(root, query, ledger, include_hidden, &[])?.0)
}

/// `recall_all_with` with the per-scope selections the hit writer needs beside the answer.
fn recall_all_internal(
    root: &Path,
    query: &str,
    ledger: &Ledger,
    include_hidden: bool,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
) -> Result<(MemoryRecall, Vec<ScopeSelection>), LedgerError> {
    let (mut recall, projects, caller) =
        recall_project_single(root, query, ledger, include_hidden, tag_filters)?;
    let mut selections = vec![project_selection(&recall, &projects, &caller)];
    if let Some(global) = global_many(
        root,
        &[query.to_string()],
        ledger,
        include_hidden,
        Haystack::KeyClaim,
        tag_filters,
        true,
    ) {
        let omitted = global.omitted.first().copied().unwrap_or(0);
        if let Some(grec) = global.recalls.into_iter().next() {
            selections.push(global_selection(&grec));
            merge_global_into(&mut recall, grec, omitted);
        }
    }
    Ok((recall, selections))
}

/// The project-only single-query selection `recall_all_with` merges globals around: the search
/// trip, or the whole read past the term cap and after a suspect screen, exactly as before #20.
fn recall_project_single(
    root: &Path,
    query: &str,
    ledger: &Ledger,
    include_hidden: bool,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
) -> Result<(MemoryRecall, HashMap<String, String>, String), LedgerError> {
    if query.split_whitespace().count() > memory_search::MAX_QUERY_TERMS {
        return recall_whole_counted(root, query, ledger, include_hidden, tag_filters);
    }
    let caller = project(root)?;
    let now_ns = crate::remind_store::now_ns()?;
    let queries = [query.to_string()];
    let searched = match search_with(
        ledger,
        &caller,
        &SearchRequest {
            queries: &queries,
            haystack: Haystack::KeyClaim,
            include_hidden,
            tags: tag_filters,
        },
        now_ns,
    )? {
        SearchOutcome::Searched(searched) => *searched,
        SearchOutcome::Suspect { .. } => {
            return recall_whole_counted(root, query, ledger, include_hidden, tag_filters)
        }
    };
    // §4.2 as amended 2026-12-15: candidates are the searched pool's entries — only rows the
    // search already returned are read for, and scores are taken before selection so the
    // partial 5-cap is score-aware too.
    // Visibility degrade (2026-12-16): the same one trail read names the
    // long-quiet-expired ids demoted above score within their tier.
    let (scores, stale_ids) =
        strength_and_stale(ledger, &searched.ledger.entries, &searched.view, now_ns);
    let mut recall = memory::recall_ledger_view_in_tags_scored(
        root,
        query,
        &searched.ledger,
        searched.present,
        None,
        Some(&searched.view),
        include_hidden,
        Some(&searched.conflicts),
        Haystack::KeyClaim,
        tag_filters,
        Some(&scores),
        Some(&memory::StaleContext::demote(&stale_ids)),
        now_ns,
    );
    let display = display_union(&searched);
    decorate_hits(&mut recall, &display, &searched.display_view);
    if searched.unreadable > 0 {
        recall.lifecycle_unreadable = Some(searched.unreadable);
        recall.lifecycle_hint = Some(memory::LIFECYCLE_UNREADABLE_HINT.to_string());
    }
    Ok((recall, searched.projects, caller))
}

/// Today's whole-ledger, project-only recall: every row read and decoded, then the same
/// decision. Kept as the oracle the merged answer is tested against when no global matches,
/// and as the eval's baseline. It never merges globals and never emits.
pub fn recall_whole_with(
    root: &Path,
    query: &str,
    ledger: &Ledger,
    include_hidden: bool,
) -> Result<MemoryRecall, LedgerError> {
    Ok(recall_whole_counted(root, query, ledger, include_hidden, &[])?.0)
}

/// One query's global selection, capped and labelled, beside the lifecycle view `--keys`
/// states its rows from. `None` when the global read failed in any way (#20 §4.1 failure
/// isolation: a dropped global selection degrades to the project-only answer).
struct GlobalMany {
    recalls: Vec<MemoryRecall>,
    omitted: Vec<usize>,
    view: crate::memory_lifecycle::LifecycleView,
}

/// The global-lessons selection over the same queries a project selection ran (#20 §4.1): a
/// second `search_with` trip bound to `GLOBAL_PROJECT` (its component is itself alone), the
/// whole-ledger read past the term cap or after a suspect screen. Any failure — SQL error,
/// undecodable global row — is `None`, never an error: globals are an optional read here.
/// `score_ordering` is the layer-2 content recall's (§4.2 as amended 2026-12-15): layer 1
/// (`--keys`) passes false and its global group keeps today's order and cap.
fn global_many(
    root: &Path,
    queries: &[String],
    ledger: &Ledger,
    include_hidden: bool,
    haystack: Haystack,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
    score_ordering: bool,
) -> Option<GlobalMany> {
    let global = global_project();
    let over_cap = queries
        .iter()
        .any(|q| q.split_whitespace().count() > memory_search::MAX_QUERY_TERMS);
    let (raw, view, scores) = if over_cap {
        let read = ledger.read_with_lifecycle_counted(global).ok()?;
        let entries = read.ledger;
        let present = !entries.entries.is_empty();
        let unreadable = read.rows.unreadable;
        let now_ns = crate::remind_store::now_ns().ok()?;
        let view =
            crate::memory_lifecycle::fold(&entries, read.rows.events, unreadable, now_ns, None);
        let (scores, stale_ids) = if score_ordering {
            let (scores, stale) = strength_and_stale(ledger, &entries.entries, &view, now_ns);
            (Some(scores), Some(stale))
        } else {
            (None, None)
        };
        let stale_ctx = stale_ids.as_ref().map(memory::StaleContext::demote);
        let recalls = queries
            .iter()
            .map(|q| {
                memory::recall_ledger_view_in_tags_scored(
                    root,
                    q,
                    &entries,
                    present,
                    None,
                    Some(&view),
                    include_hidden,
                    None,
                    haystack,
                    tag_filters,
                    scores.as_ref(),
                    stale_ctx.as_ref(),
                    now_ns,
                )
            })
            .collect::<Vec<_>>();
        let mut recalls = recalls;
        for recall in &mut recalls {
            decorate_hits(recall, &entries, &view);
        }
        (recalls, view, scores)
    } else {
        let now_ns = crate::remind_store::now_ns().ok()?;
        let searched = match search_with(
            ledger,
            global,
            &SearchRequest {
                queries,
                haystack,
                include_hidden,
                tags: tag_filters,
            },
            now_ns,
        )
        .ok()?
        {
            SearchOutcome::Searched(searched) => *searched,
            SearchOutcome::Suspect {
                trips,
                server_rows_read,
            } => whole_searched(ledger, global, now_ns, trips, server_rows_read).ok()?,
        };
        let (scores, stale_ids) = if score_ordering {
            let (scores, stale) =
                strength_and_stale(ledger, &searched.ledger.entries, &searched.view, now_ns);
            (Some(scores), Some(stale))
        } else {
            (None, None)
        };
        let stale_ctx = stale_ids.as_ref().map(memory::StaleContext::demote);
        let recalls = queries
            .iter()
            .map(|q| {
                memory::recall_ledger_view_in_tags_scored(
                    root,
                    q,
                    &searched.ledger,
                    searched.present,
                    None,
                    Some(&searched.view),
                    include_hidden,
                    Some(&searched.conflicts),
                    haystack,
                    tag_filters,
                    scores.as_ref(),
                    stale_ctx.as_ref(),
                    now_ns,
                )
            })
            .collect::<Vec<_>>();
        let display = display_union(&searched);
        let mut recalls = recalls;
        for recall in &mut recalls {
            decorate_hits(recall, &display, &searched.display_view);
        }
        let view = searched.view.clone();
        (recalls, view, scores)
    };
    let mut omitted = Vec::with_capacity(raw.len());
    let mut recalls = Vec::with_capacity(raw.len());
    for mut recall in raw {
        omitted.push(cap_global_hits(&mut recall, scores.as_ref()));
        recalls.push(recall);
    }
    Some(GlobalMany {
        recalls,
        omitted,
        view,
    })
}

/// The 5-per-query global cap (#20 §4.1/D2): a full-term selection is chosen by recorded_at
/// desc then id desc (SessionStart's order) and then displayed in key/id order; a partial
/// selection keeps the partial ranking `select_terms` already capped it in. Every kept hit is
/// labelled `scope: "global"` with its `origin_project`. Returns the omitted count.
///
/// Under explicit-recall score ordering (2c §4.2 as amended 2026-12-15) score desc sits above
/// both tiebreak chains — the cap picks the top 5 by (score, recorded_at, id) and displays them
/// by (score, key, id) — and with `scores` None or all-zero both chains are today's, so the
/// kept set and their order are byte-identical to the pre-amendment cap. Visibility degrade
/// (2026-12-16) sits above score in both chains, keyed on the hits' own `stale` mark (only
/// layer-2 hits carry it): fresh globals fill the cap before long-quiet-expired ones, which
/// are still returned when room remains. Partials keep `select_terms`' order (already
/// stale-aware) and are simply truncated, as before.
fn cap_global_hits(recall: &mut MemoryRecall, scores: Option<&HashMap<String, f64>>) -> usize {
    let by_stale = |a: &memory::MemoryHit, b: &memory::MemoryHit| a.stale.cmp(&b.stale);
    let by_score = |a: &memory::MemoryHit, b: &memory::MemoryHit| {
        scores
            .and_then(|scores| scores.get(b.entry.id.as_str()))
            .copied()
            .unwrap_or(0.0)
            .partial_cmp(
                &scores
                    .and_then(|scores| scores.get(a.entry.id.as_str()))
                    .copied()
                    .unwrap_or(0.0),
            )
            .unwrap_or(std::cmp::Ordering::Equal)
    };
    for hit in &mut recall.hits {
        hit.scope = Some("global".into());
        hit.origin_project = hit.entry.origin_project.clone();
    }
    if recall.hits.is_empty() {
        return 0;
    }
    let partial = recall.match_kind.is_some();
    recall.global_match_kind = Some(if partial { "partial" } else { "all" }.into());
    const CAP: usize = 5;
    if recall.hits.len() <= CAP {
        return 0;
    }
    let omitted = recall.hits.len() - CAP;
    if partial {
        recall.hits.truncate(CAP);
        return omitted;
    }
    let mut hits = std::mem::take(&mut recall.hits);
    hits.sort_by(|a, b| {
        by_stale(a, b)
            .then_with(|| by_score(a, b))
            .then(b.entry.recorded_at.cmp(&a.entry.recorded_at))
            .then(b.entry.id.cmp(&a.entry.id))
    });
    hits.truncate(CAP);
    hits.sort_by(|a, b| {
        by_stale(a, b)
            .then_with(|| by_score(a, b))
            .then(a.entry.key.cmp(&b.entry.key))
            .then(a.entry.id.cmp(&b.entry.id))
    });
    recall.hits = hits;
    omitted
}

/// Appends one capped global selection after the project hits (#20 §4.1): the project hits,
/// their order and the project `match` are untouched; the global selection's kind and the
/// omitted count ride beside them.
fn merge_global_into(project: &mut MemoryRecall, global: MemoryRecall, omitted: usize) {
    if omitted > 0 {
        project.global_omitted = Some(omitted);
    }
    if global.global_match_kind.is_some() {
        project.global_match_kind = global.global_match_kind.clone();
    }
    project.hits.extend(global.hits);
}

/// One scope selection for one query, as `write_hit_rows` consumes it: the scope's own
/// full/partial status computed inside that selection, and each hit's entry-own stored
/// project with whether the lifecycle fold hides it.
struct ScopeSelection {
    full_term: bool,
    hits: Vec<(String, String, bool)>,
}

/// The display ledger of a searched answer: the selection ledger plus any tree row it does
/// not already hold (§4.3's answer ∪ tree union; normally the tree row is the same body the
/// answer would carry for that id, so the answer's copy wins).
fn display_union(searched: &Searched) -> MemoryLedger {
    let mut entries = searched.ledger.entries.clone();
    let held: std::collections::HashSet<String> = entries.iter().map(|e| e.id.clone()).collect();
    for entry in &searched.tree.entries {
        if !held.contains(&entry.id) {
            entries.push(entry.clone());
        }
    }
    MemoryLedger {
        schema: searched.ledger.schema,
        entries,
    }
}

/// 2b §5.1/§5.2 display decoration: fill each hit's `parent` (effective parent's key),
/// `children` (visible effective children, only when > 0) and `path` (layer-1 ancestor keys,
/// root-first) from the display fold — over the whole ledger on a whole read, over answer ∪
/// tree on a search. Runs after selection, over hits selection already chose; it can narrow
/// nothing. A disabled view carries no states, hence no decoration (§2.1).
fn decorate_hits(
    recall: &mut MemoryRecall,
    display: &MemoryLedger,
    view: &crate::memory_lifecycle::LifecycleView,
) {
    use crate::memory_lifecycle::{effective_parent, MAX_ANCESTORS};
    let mut tally: HashMap<String, usize> = HashMap::new();
    for entry in memory::active_entries(display) {
        let visible = view
            .entries
            .get(&entry.id)
            .is_some_and(|s| !s.state.is_hidden());
        if visible {
            if let Some(parent_id) = effective_parent(view, display, &entry.id) {
                *tally.entry(parent_id).or_default() += 1;
            }
        }
    }
    let key_of: HashMap<&str, &str> = display
        .entries
        .iter()
        .map(|e| (e.id.as_str(), e.key.as_str()))
        .collect();
    for hit in &mut recall.hits {
        if let Some(parent_id) = effective_parent(view, display, &hit.entry.id) {
            hit.parent = key_of.get(parent_id.as_str()).map(|k| (*k).to_string());
            // The ancestor chain by repeated effective-parent steps, at most
            // `MAX_ANCESTORS` ancestors (§2.2's one wording), root-first, own key last.
            let mut chain: Vec<String> = vec![hit.entry.key.clone()];
            let mut cur = hit.entry.id.clone();
            for _ in 0..MAX_ANCESTORS {
                let Some(pid) = effective_parent(view, display, &cur) else {
                    break;
                };
                let Some(key) = key_of.get(pid.as_str()) else {
                    break;
                };
                chain.push((*key).to_string());
                cur = pid;
            }
            if chain.len() > 1 {
                chain.reverse();
                hit.path = Some(chain.join(" > "));
            }
        }
        if let Some(n) = tally.get(&hit.entry.id).filter(|n| **n > 0) {
            hit.children = Some(*n);
        }
    }
}

fn hit_hidden(hit: &memory::MemoryHit) -> bool {
    hit.lifecycle
        .as_deref()
        .and_then(crate::memory_lifecycle::State::parse)
        .is_some_and(|state| state.is_hidden())
}

fn project_selection(
    recall: &MemoryRecall,
    projects: &HashMap<String, String>,
    caller: &str,
) -> ScopeSelection {
    ScopeSelection {
        full_term: recall.match_kind.is_none(),
        hits: recall
            .hits
            .iter()
            .map(|hit| {
                (
                    projects
                        .get(hit.entry.id.as_str())
                        .cloned()
                        .unwrap_or_else(|| caller.to_string()),
                    hit.entry.id.clone(),
                    hit_hidden(hit),
                )
            })
            .collect(),
    }
}

fn global_selection(recall: &MemoryRecall) -> ScopeSelection {
    ScopeSelection {
        // The global selection's own status, never the project `match` field (#20 §6.5).
        full_term: recall.global_match_kind.as_deref() != Some("partial")
            && recall.match_kind.is_none(),
        hits: recall
            .hits
            .iter()
            .map(|hit| {
                (
                    global_project().to_string(),
                    hit.entry.id.clone(),
                    hit_hidden(hit),
                )
            })
            .collect(),
    }
}

/// What the single hit writer wrote and failed to write, for the usage row (§11): counts
/// only, never ids. Recall latency and success stay independent of the write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HitCounts {
    pub written: usize,
    pub failed: usize,
}

/// The UTC `YYYY-MM-DD` day an instant falls on: the `day` a use row carries (2c §1). One
/// computation, shared by the hit writer and the cited writer below, so the two kinds can never
/// disagree about which day a trail was laid on.
fn utc_day(ns: i128) -> String {
    let days = ns.div_euclid(1_000_000_000).div_euclid(86_400);
    let (year, month, day) = crate::measure::civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The one cited writer (2c §2.2/§2.3): the only code that writes a `use` row — the row behind
/// `cort memory use <id>`, where the agent itself asserts it relied on the entry. It shares
/// `write_hit_rows`' table, keying and day with it: one row per `(entry's own project, entry,
/// day, kind)`, `INSERT OR IGNORE`, deduped by the PK. Unlike the hit writer this write is the
/// verb's whole purpose, so failures are reported, under the checked-write rule every write
/// verb follows: a lost response is settled by reading the row back, and an unreadable answer
/// is `OutcomeUnknown`. Returns `(already, day)`: `already` is true when today's row already
/// stood (a same-day repeat, or a read-back that found the row).
pub(crate) fn write_use_row(
    ledger: &Ledger,
    stored: &str,
    entry: &str,
) -> Result<(bool, String), LedgerError> {
    let day = utc_day(crate::remind_store::now_ns()?);
    let args = vec![
        Cell::Text(stored.into()),
        Cell::Text(entry.into()),
        Cell::Text(day.clone()),
    ];
    match execute_provisioned(
        ledger.db(),
        "INSERT OR IGNORE INTO project_memory_use (project, entry, day, kind) VALUES (?, ?, ?, 'use')",
        args,
    ) {
        Ok(result) if result.affected_row_count == 1 => Ok((false, day)),
        Ok(result) if result.affected_row_count == 0 => Ok((true, day)),
        Ok(_) => Err(LedgerError::Message(
            "insert affected more than one row".into(),
        )),
        Err(error) if outcome_unknown(&error) => match ledger.db().execute(
            "SELECT 1 FROM project_memory_use WHERE project = ? AND entry = ? AND day = ? AND kind = 'use'",
            vec![
                Cell::Text(stored.into()),
                Cell::Text(entry.into()),
                Cell::Text(day.clone()),
            ],
        ) {
            Ok(found) if !found.rows.is_empty() => Ok((true, day)),
            Ok(_) => Err(LedgerError::NotRecorded { kind: error.kind }),
            Err(_) => Err(LedgerError::OutcomeUnknown {
                id: entry.to_string(),
                key: Some(entry.to_string()),
                kind: error.kind,
            }),
        },
        Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
    }
}

/// The one hit writer (2c §2.3, adopted by #20 §6.5): the only code that writes `hit` use
/// rows. One selection per query per scope; full-term selections of 1–5 hits write, hidden
/// hits never do, duplicate `(project, entry)` pairs across queries write once, in one
/// best-effort pipeline of `INSERT OR IGNORE` keyed by each entry's own stored project
/// (`GLOBAL_PROJECT` for globals). Every failure is swallowed into the counts. Storage lands
/// here with #20 t3 because 2c t2 has not shipped yet — when it does, it adopts this table
/// and writer unchanged; there is no second hit path. No scoring reads this table in phase 1.
fn write_hit_rows(ledger: &Ledger, selections: &[ScopeSelection]) -> HitCounts {
    let mut rows: Vec<(String, String)> = Vec::new();
    for selection in selections {
        if !selection.full_term || selection.hits.is_empty() || selection.hits.len() > 5 {
            continue;
        }
        for (stored, entry, hidden) in &selection.hits {
            if *hidden {
                continue;
            }
            let row = (stored.clone(), entry.clone());
            if !rows.contains(&row) {
                rows.push(row);
            }
        }
    }
    if rows.is_empty() {
        return HitCounts::default();
    }
    let attempted = rows.len();
    let day = match crate::remind_store::now_ns() {
        Ok(ns) => utc_day(ns),
        Err(_) => {
            return HitCounts {
                written: 0,
                failed: attempted,
            }
        }
    };
    let stmts: Vec<Stmt> = rows
        .iter()
        .map(|(stored, entry)| {
            Stmt::new(
                "INSERT OR IGNORE INTO project_memory_use (project, entry, day, kind) VALUES (?, ?, ?, 'hit')",
                vec![
                    Cell::Text(stored.clone()),
                    Cell::Text(entry.clone()),
                    Cell::Text(day.clone()),
                ],
            )
        })
        .collect();
    match pipeline_provisioned(&ledger.db, &stmts) {
        Ok(_) => HitCounts {
            written: attempted,
            failed: 0,
        },
        Err(_) => HitCounts {
            written: 0,
            failed: attempted,
        },
    }
}

/// What `cort memory recall` was asked: the positional query, every `--also`, `--keys` and
/// `--all`. Named fields, so the two flags cannot be passed in each other's place.
pub struct RecallRequest<'a> {
    pub query: &'a str,
    pub also: &'a [String],
    pub keys: bool,
    pub include_hidden: bool,
    /// Raw `--tag` arguments (2b §4.2), AND-ed over the positional query and every
    /// `--also` alike, in layer 1 and layer 2; parsed once by `recall_report_counted_with`
    /// through `lifecycle_store::parse_tag_filters` (refused before any read), then
    /// threaded as `TagFilter`s into every trip. Empty is today's answer, byte for byte.
    pub tags: &'a [String],
}

/// What `cort memory recall` answers, with the counts its usage row carries (#20 §11,
/// 2c §2.3): the report value, the hit writer's counts, and how many global hits the merge
/// showed and omitted. `main.rs` copies the counts into the usage row and changes nothing
/// else — emission lives here, never in `main`.
pub struct RecallReport {
    pub value: Value,
    pub hits_written: HitCounts,
    pub global_hits: usize,
    pub global_omitted: usize,
}

/// What `cort memory recall` answers. One query without `--also` or `--keys` is
/// `recall_all_with`'s answer, exactly as before those flags existed; `--keys` is
/// `recall_keys_with` and `--also` alone is `recall_many_with`, the positional query first.
///
/// This is the explicit-recall entry point: full-term hits emit `hit` use rows through the
/// single writer (2c §2.3/#20 §6.5) after the selections are computed, best effort —
/// `--keys` never calls the writer. `recall_all_with`/`recall_many_with` are the read-only
/// selections underneath; `recalled_with` (wake) writes nothing.
pub fn recall_report_with(
    root: &Path,
    req: &RecallRequest,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    Ok(recall_report_counted_with(root, req, ledger)?.value)
}

/// `recall_report_with`, with the usage-row counts (`RecallReport`).
pub fn recall_report_counted_with(
    root: &Path,
    req: &RecallRequest,
    ledger: &Ledger,
) -> Result<RecallReport, LedgerError> {
    // 2b §4.2: every `--tag` parsed (and refused) from the arguments alone, before any read.
    let tags = crate::lifecycle_store::parse_tag_filters(req.tags)?;
    if !req.keys && req.also.is_empty() {
        let (recall, selections) =
            recall_all_internal(root, req.query, ledger, req.include_hidden, &tags)?;
        let global_hits = recall
            .hits
            .iter()
            .filter(|hit| hit.scope.as_deref() == Some("global"))
            .count();
        let global_omitted = recall.global_omitted.unwrap_or(0);
        let mut value = serde_json::to_value(&recall).unwrap_or(Value::Null);
        let queries = [req.query.to_string()];
        add_miss(
            &mut value,
            root,
            &queries,
            ledger,
            req.include_hidden,
            &tags,
        );
        add_when_used(&mut value);
        let hits_written = write_hit_rows(ledger, &selections);
        return Ok(RecallReport {
            value,
            hits_written,
            global_hits,
            global_omitted,
        });
    }
    let queries: Vec<String> = std::iter::once(req.query.to_string())
        .chain(req.also.iter().cloned())
        .collect();
    if req.keys {
        let (value, global_hits, global_omitted) =
            recall_keys_internal(root, &queries, ledger, req.include_hidden, &tags)?;
        Ok(RecallReport {
            value,
            hits_written: HitCounts::default(),
            global_hits,
            global_omitted,
        })
    } else {
        let (mut value, selections, global_hits, global_omitted) =
            recall_many_internal(root, &queries, ledger, req.include_hidden, &tags)?;
        add_miss(
            &mut value,
            root,
            &queries,
            ledger,
            req.include_hidden,
            &tags,
        );
        add_when_used(&mut value);
        let hits_written = write_hit_rows(ledger, &selections);
        Ok(RecallReport {
            value,
            hits_written,
            global_hits,
            global_omitted,
        })
    }
}

/// Says under `miss` why a content recall came back empty: the words no entry holds, and up to
/// three entries that hold some but under half. The search returns no such rows, so this reads the
/// whole project ledger once, on an empty answer only. A failed read leaves the answer as it was:
/// the recall itself succeeded.
fn add_miss(
    report: &mut Value,
    root: &Path,
    queries: &[String],
    ledger: &Ledger,
    include_hidden: bool,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
) {
    let empty = report["hits"].as_array().is_some_and(|h| h.is_empty());
    if report["ledger_status"] != "present" || !empty {
        return;
    }
    let miss = || -> Result<memory::RecallMiss, LedgerError> {
        let read = ledger.read_with_lifecycle_counted(&project(root)?)?;
        let now_ns = crate::remind_store::now_ns()?;
        let view = crate::memory_lifecycle::fold(
            &read.ledger,
            read.rows.events,
            read.rows.unreadable,
            now_ns,
            None,
        );
        Ok(memory::recall_miss(
            queries,
            &read.ledger,
            &view,
            include_hidden,
            tag_filters,
        ))
    };
    if let Ok(miss) = miss() {
        report["miss"] = json!(miss);
    }
}

/// The lean lines of `miss`, after `no hits`: the absent words, then one line per near entry of
/// three TAB-separated fields -- id8, key, the words it holds.
fn render_miss_lean(miss: &Value) -> String {
    use crate::memory_tiers::lean_field;
    let words = |list: &Value| {
        list.as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(lean_field)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = String::new();
    let absent = words(&miss["absent_terms"]);
    if !absent.is_empty() {
        out.push_str(&format!("in no project entry searched: {absent}\n"));
    }
    let nearest = miss["nearest"].as_array().map_or(&[][..], Vec::as_slice);
    if !nearest.is_empty() {
        out.push_str("nearest, holding under half the words (leads, not hits):\n");
    }
    for near in nearest {
        let id: String = near["id"].as_str().unwrap_or("").chars().take(8).collect();
        out.push_str(&format!(
            "{}\t{}\t{} of {}: {}\n",
            lean_field(&id),
            lean_field(near["key"].as_str().unwrap_or("")),
            near["matched_terms"].as_array().map_or(0, Vec::len),
            near["of"],
            words(&near["matched_terms"]),
        ));
    }
    out
}

/// The citation prompt on a content answer (#25, on trial with `hook_recall::HEADER`'s): how to
/// say a hit was relied on. A sole hit gets its finished command, scope included, because a bare
/// global id is refused as unknown. Several get a placeholder: a prefilled id would be copied for
/// a hit nobody used. Absent with no hits.
fn add_when_used(report: &mut Value) {
    let Some(hits) = report["hits"].as_array().filter(|hits| !hits.is_empty()) else {
        return;
    };
    let sole = match hits.as_slice() {
        [only] => only["id"].as_str().and_then(|id| id.get(..8)).map(|id| {
            let scope = if only["scope"] == "global" {
                " --scope global"
            } else {
                ""
            };
            format!("{id}{scope}")
        }),
        _ => None,
    };
    let target = sole.unwrap_or_else(|| {
        "<first 8 characters of its id> (add --scope global for a global hit)".to_string()
    });
    report["when_used"] = json!(format!(
        "if a hit shapes your answer or action, run: cort memory use {target}"
    ));
}

/// The one stderr line `--keys --lean` prints when lifecycle rows could not be read (stdout keeps
/// its five-field hit lines); `None` when every row was read.
pub fn lifecycle_unreadable_line(report: &Value) -> Option<String> {
    let n = report
        .get("lifecycle_unreadable")?
        .as_u64()
        .filter(|n| *n > 0)?;
    let hint = memory::LIFECYCLE_UNREADABLE_HINT;
    // The hint opens by saying what the count already says.
    let hint = hint
        .strip_prefix("some lifecycle rows could not be read; ")
        .unwrap_or(hint);
    Some(format!(
        "cort memory: {n} lifecycle rows could not be read; {hint}"
    ))
}

/// `s` as one double-quoted shell word: `\`, `"`, `$` and backtick escaped.
fn shell_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        if matches!(c, '\\' | '"' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The step `--keys` names after its rows: the content search of the same queries. One query
/// asks for the same words in the other language; several are repeated as `--also`.
fn keys_next(
    queries: &[String],
    include_hidden: bool,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
) -> String {
    let mut next = String::from("cort memory recall");
    for (i, query) in queries.iter().enumerate() {
        if i > 0 {
            next.push_str(" --also");
        }
        next.push(' ');
        next.push_str(&shell_quote(query));
    }
    if queries.len() < 2 {
        next.push_str(" --also \"<the same words in the other language>\"");
    }
    if include_hidden {
        next.push_str(" --all");
    }
    // 2b §4.2: the filter rides along, each flag shell-quoted (§4.2's escaping, the same
    // `shell_quote` the queries get), so the suggested command reproduces it byte for byte.
    for filter in tag_filters {
        next.push_str(" --tag ");
        next.push_str(&shell_quote(&filter.render()));
    }
    next
}

/// What one targeted recall answered: the hits for its queries, or that the integrity screen
/// returned a row and the search cannot vouch for the ledger. A caller that passes
/// `escalate_suspect: true` to [`recalled_with`] never sees `Suspect` -- the whole-ledger read
/// answered instead, exactly as `recall_each` always has.
pub enum Recalled {
    Hits(Vec<MemoryRecall>),
    Suspect {
        /// Search trips spent before the screen spoke, the suspect one included.
        trips: usize,
        /// The server's `rows_read` over every statement of those trips; `None` when any
        /// statement's result did not report it.
        server_rows_read: Option<u64>,
    },
}

/// Several queries over one search, each query's own recall over the merged rows: the one
/// search-and-view path `recall_each` and the wake brief's related-memory section share
/// (#19 §5, §13.10), so recall and the brief make the same decision. `escalate_suspect` is
/// the caller's explicit choice -- `recall_each` and CLI `cort wake` pass `true` (a suspect
/// screen is answered through the whole-ledger read, `whole_searched`), `hook-wake` passes
/// `false` (it ends its section as unavailable rather than spend a second read); it is never
/// inferred from a watchdog or any other ambient state. The returned `Searched` is `Some`
/// exactly on `Recalled::Hits`: it carries the merged ledger the hits were viewed over, which
/// `recall_each`'s reports still need.
pub fn recalled_with(
    root: &Path,
    queries: &[String],
    ledger: &Ledger,
    include_hidden: bool,
    haystack: Haystack,
    escalate_suspect: bool,
) -> Result<(Recalled, Option<Searched>), LedgerError> {
    recalled_with_tags(
        root,
        queries,
        ledger,
        include_hidden,
        haystack,
        escalate_suspect,
        &[],
        false,
    )
}

/// `recalled_with` under `--tag` filters (2b §4.2): the same search-and-view path, the
/// filters threaded into its `SearchRequest` (so the trip's resend decision is tag-aware,
/// §4.1.3) and into each query's pool cut. `score_ordering` (2c §4.2 as amended 2026-12-15)
/// is explicit layer-2 recall only — `recalled_with`'s wake callers pass false through the
/// wrapper above and keep their order.
#[allow(clippy::too_many_arguments)]
fn recalled_with_tags(
    root: &Path,
    queries: &[String],
    ledger: &Ledger,
    include_hidden: bool,
    haystack: Haystack,
    escalate_suspect: bool,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
    score_ordering: bool,
) -> Result<(Recalled, Option<Searched>), LedgerError> {
    let project = project(root)?;
    let now_ns = crate::remind_store::now_ns()?;
    let searched = match search_with(
        ledger,
        &project,
        &SearchRequest {
            queries,
            haystack,
            include_hidden,
            tags: tag_filters,
        },
        now_ns,
    )? {
        SearchOutcome::Searched(searched) => *searched,
        SearchOutcome::Suspect {
            trips,
            server_rows_read,
        } => {
            if !escalate_suspect {
                return Ok((
                    Recalled::Suspect {
                        trips,
                        server_rows_read,
                    },
                    None,
                ));
            }
            whole_searched(ledger, &project, now_ns, trips, server_rows_read)?
        }
    };
    // §4.2 as amended 2026-12-15: one bounded score read over the searched pool serves every
    // query in the batch; a failed read degrades to all-zero scores inside `strength_scores`.
    // Visibility degrade (2026-12-16): the same trail read also names the
    // long-quiet-expired ids. Explicit recall (score ordering) demotes them within their
    // tier — its provisioning score read is unchanged. Wake's related-memory (no score
    // ordering) only marks them, for its `[stale]` suffix, and must not pay a provisioning
    // read inside the read-only hook: `wake_stale_ids` screens fold-only first (usually
    // no read at all) and otherwise reads recent rows without creating anything. Layer 1
    // keeps no stale context at all — its rows are unmarked and unordered by degrade.
    let content = matches!(haystack, Haystack::KeyClaim);
    let (scores, stale_ids) = if score_ordering && content {
        let (scores, stale) =
            strength_and_stale(ledger, &searched.ledger.entries, &searched.view, now_ns);
        (Some(scores), Some(stale))
    } else if content {
        (
            None,
            Some(wake_stale_ids(
                ledger,
                &searched.ledger.entries,
                &searched.view,
                now_ns,
            )),
        )
    } else {
        (None, None)
    };
    let stale_ctx = stale_ids.as_ref().map(|ids| {
        if score_ordering {
            memory::StaleContext::demote(ids)
        } else {
            memory::StaleContext::mark_only(ids)
        }
    });
    let recalls = queries
        .iter()
        .map(|query| {
            memory::recall_ledger_view_in_tags_scored(
                root,
                query,
                &searched.ledger,
                searched.present,
                None,
                Some(&searched.view),
                include_hidden,
                Some(&searched.conflicts),
                haystack,
                tag_filters,
                scores.as_ref(),
                stale_ctx.as_ref(),
                now_ns,
            )
        })
        .collect();
    let display = display_union(&searched);
    let mut recalls = recalls;
    for recall in &mut recalls {
        decorate_hits(recall, &display, &searched.display_view);
    }
    Ok((Recalled::Hits(recalls), Some(searched)))
}

/// Several queries over one search: each query's own recall over the merged rows, with the
/// conflict keys the database computed over every row; over the whole ledger (`whole_searched`)
/// when the integrity screen finds a suspect row.
fn recall_each(
    root: &Path,
    queries: &[String],
    ledger: &Ledger,
    include_hidden: bool,
    haystack: Haystack,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
) -> Result<(Vec<MemoryRecall>, Searched), LedgerError> {
    let max = memory_search::MAX_QUERY_TERMS;
    for (i, query) in queries.iter().enumerate() {
        let terms = query.split_whitespace().count();
        if terms > max {
            return Err(LedgerError::Refused {
                code: "memory_recall_too_many_terms",
                message: format!(
                    "query {i} has {terms} terms; --also and --keys take at most {max} per query"
                ),
                detail: json!({"query": i, "terms": terms, "max": max}),
            });
        }
    }
    // Escalating, as recall always has: a suspect screen answers through the whole read.
    // Score ordering rides the content haystack only (2c §4.2 as amended 2026-12-15): layer 1
    // (`--keys`, `Haystack::Key`) keeps today's order.
    let (recalled, searched) = recalled_with_tags(
        root,
        queries,
        ledger,
        include_hidden,
        haystack,
        true,
        tag_filters,
        matches!(haystack, Haystack::KeyClaim),
    )?;
    match recalled {
        Recalled::Hits(recalls) => Ok((
            recalls,
            searched.ok_or_else(|| {
                LedgerError::Message("recalled hits without their searched ledger".into())
            })?,
        )),
        Recalled::Suspect { .. } => Err(LedgerError::Message(
            "an escalating recall cannot answer suspect".into(),
        )),
    }
}

/// Every query's hits in its own order, the queries in argument order, each entry once at its
/// first occurrence with the indexes of every query that found it.
fn first_occurrences(recalls: &[MemoryRecall]) -> Vec<(&memory::MemoryHit, Vec<usize>)> {
    let mut out: Vec<(&memory::MemoryHit, Vec<usize>)> = Vec::new();
    let mut at: HashMap<&str, usize> = HashMap::new();
    for (index, recall) in recalls.iter().enumerate() {
        for hit in &recall.hits {
            match at.get(hit.entry.id.as_str()) {
                Some(&n) => out[n].1.push(index),
                None => {
                    at.insert(&hit.entry.id, out.len());
                    out.push((hit, vec![index]));
                }
            }
        }
    }
    out
}

/// The fields `--also` and `--keys` share: `ledger_status`, each query's own answer under
/// `queries` (`match_kind` `all` or `partial`, hits as ids with their own `matched_terms`), the
/// combined `hits`, and the lifecycle disclosure recall gives.
fn many_report(
    queries: &[String],
    recalls: &[MemoryRecall],
    searched: &Searched,
    hits: Vec<Value>,
    global_omitted: usize,
) -> Value {
    let per_query: Vec<Value> = queries
        .iter()
        .zip(recalls)
        .map(|(query, recall)| {
            let hits: Vec<Value> = recall
                .hits
                .iter()
                .map(|hit| {
                    let mut row = json!({"id": hit.entry.id});
                    if let Some(terms) = &hit.matched_terms {
                        row["matched_terms"] = json!(terms);
                    }
                    row
                })
                .collect();
            let mut entry = json!({
                "query": query,
                "match_kind": if recall.match_kind.is_some() { "partial" } else { "all" },
                "hits": hits,
            });
            // The global selection's own kind per query (#20 §4.1), absent when it is empty;
            // the query's `match_kind` above still describes the project selection.
            if let Some(kind) = &recall.global_match_kind {
                entry["global_match_kind"] = json!(kind);
            }
            entry
        })
        .collect();
    let mut report = json!({
        "ledger_status": if searched.present { "present" } else { "absent" },
        "queries": per_query,
        "hits": hits,
    });
    if searched.unreadable > 0 {
        report["lifecycle_unreadable"] = json!(searched.unreadable);
        report["lifecycle_hint"] = json!(memory::LIFECYCLE_UNREADABLE_HINT);
    }
    if global_omitted > 0 {
        report["global_omitted"] = json!(global_omitted);
    }
    report
}

/// A global hit's origin in short form (#20 §4.1/§9): the first 8 characters of the opaque
/// origin project digest — project ids are digests, and no name mapping exists to render.
fn origin_short(origin: &str) -> String {
    origin.chars().take(8).collect()
}

/// `cort memory recall "<q1>" --also "<q2>"`: every query in one search. Each top-level hit is
/// recall's hit for its entry without `matched_terms`, plus `matched_queries`; each query's own
/// answer is under `queries`.
pub fn recall_many_with(
    root: &Path,
    queries: &[String],
    ledger: &Ledger,
    include_hidden: bool,
) -> Result<Value, LedgerError> {
    Ok(recall_many_internal(root, queries, ledger, include_hidden, &[])?.0)
}

/// `recall_many_with` with the writer selections and merge counts beside the report.
fn recall_many_internal(
    root: &Path,
    queries: &[String],
    ledger: &Ledger,
    include_hidden: bool,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
) -> Result<(Value, Vec<ScopeSelection>, usize, usize), LedgerError> {
    let (mut recalls, searched) = recall_each(
        root,
        queries,
        ledger,
        include_hidden,
        Haystack::KeyClaim,
        tag_filters,
    )?;
    let caller = project(root)?;
    let mut selections: Vec<ScopeSelection> = recalls
        .iter()
        .map(|recall| project_selection(recall, &searched.projects, &caller))
        .collect();
    let mut global_omitted = 0usize;
    if let Some(global) = global_many(
        root,
        queries,
        ledger,
        include_hidden,
        Haystack::KeyClaim,
        tag_filters,
        true,
    ) {
        for (recall, (grec, omitted)) in recalls.iter_mut().zip(
            global
                .recalls
                .into_iter()
                .zip(global.omitted.iter().copied()),
        ) {
            global_omitted += omitted;
            selections.push(global_selection(&grec));
            merge_global_into(recall, grec, omitted);
        }
    }
    let hits: Vec<Value> = first_occurrences(&recalls)
        .into_iter()
        .map(|(hit, matched)| {
            let mut row = serde_json::to_value(hit).unwrap_or(Value::Null);
            if let Value::Object(fields) = &mut row {
                fields.remove("matched_terms");
                fields.insert("matched_queries".into(), json!(matched));
            }
            row
        })
        .collect();
    let global_hits = hits
        .iter()
        .filter(|row| row.get("scope").and_then(Value::as_str) == Some("global"))
        .count();
    let report = many_report(queries, &recalls, &searched, hits, global_omitted);
    Ok((report, selections, global_hits, global_omitted))
}

/// `cort memory recall --keys "<q>"`: layer 1, the keys alone searched. Each hit is
/// `{key, id, recorded_at_utc, state?, conflict?, matched_queries?}` -- `state` only on an
/// enabled project, `conflict: true` only when the key holds two or more active entries,
/// `matched_queries` only with two or more queries -- and `next` is the content search of the
/// same queries, as a shell command.
pub fn recall_keys_with(
    root: &Path,
    queries: &[String],
    ledger: &Ledger,
    include_hidden: bool,
) -> Result<Value, LedgerError> {
    Ok(recall_keys_internal(root, queries, ledger, include_hidden, &[])?.0)
}

/// `recall_keys_with` with the merge counts beside the report. Layer 1 writes no hit rows
/// (2c §2.3); §4.1's per-query global selection applies here exactly as in content recall:
/// a global row carries `scope: "global"` and `origin` (the origin project in short form),
/// its `state` is its global-fold state, and its conflicts are counted in the global scope.
fn recall_keys_internal(
    root: &Path,
    queries: &[String],
    ledger: &Ledger,
    include_hidden: bool,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
) -> Result<(Value, usize, usize), LedgerError> {
    let (mut recalls, searched) = recall_each(
        root,
        queries,
        ledger,
        include_hidden,
        Haystack::Key,
        tag_filters,
    )?;
    let mut global_view: Option<crate::memory_lifecycle::LifecycleView> = None;
    let mut global_omitted = 0usize;
    if let Some(global) = global_many(
        root,
        queries,
        ledger,
        include_hidden,
        Haystack::Key,
        tag_filters,
        false,
    ) {
        global_view = Some(global.view.clone());
        for (recall, (grec, omitted)) in recalls.iter_mut().zip(
            global
                .recalls
                .into_iter()
                .zip(global.omitted.iter().copied()),
        ) {
            global_omitted += omitted;
            merge_global_into(recall, grec, omitted);
        }
    }
    let mut global_hits = 0usize;
    let hits: Vec<Value> = first_occurrences(&recalls)
        .into_iter()
        .map(|(hit, matched)| {
            let mut row = serde_json::Map::new();
            row.insert("key".into(), json!(hit.entry.key));
            row.insert("id".into(), json!(hit.entry.id));
            if let Some(utc) = memory::entry_view(&hit.entry).get("recorded_at_utc") {
                row.insert("recorded_at_utc".into(), utc.clone());
            }
            let is_global = hit.scope.as_deref() == Some("global");
            let view = if is_global {
                global_view.as_ref()
            } else {
                Some(&searched.view)
            };
            if let Some(state) = view.and_then(|v| v.state_of(&hit.entry.id)) {
                row.insert("state".into(), json!(state.as_str()));
            }
            if hit.evidence_status == "conflict" {
                row.insert("conflict".into(), json!(true));
            }
            // #29: layer-1 JSON carries the expired waiting date too; --keys --lean
            // stays five fields (the row builder above never reaches lean's fields).
            if let Some(waiting) = &hit.waiting_until {
                row.insert("waiting_until".into(), json!(waiting));
            }
            // 2b §5.2: the ancestor path is layer-1 JSON only (never lean), present only when
            // the hit has an effective parent; a root hit carries none.
            if let Some(path) = &hit.path {
                row.insert("path".into(), json!(path));
            }
            if is_global {
                global_hits += 1;
                row.insert("scope".into(), json!("global"));
                if let Some(origin) = hit
                    .origin_project
                    .as_deref()
                    .or(hit.entry.origin_project.as_deref())
                {
                    row.insert("origin".into(), json!(origin_short(origin)));
                }
            }
            if queries.len() > 1 {
                row.insert("matched_queries".into(), json!(matched));
            }
            Value::Object(row)
        })
        .collect();
    let tag_filtered = !tag_filters.is_empty() && hits.is_empty();
    let mut report = many_report(queries, &recalls, &searched, hits, global_omitted);
    // 2b §4.2: `tag_filtered: true` only when `--tag` was given and the filtered selection
    // is empty — the sayable distinction `render_keys_lean` turns into its status line.
    // (`hits` is moved into `many_report` above; the flag reads the report after.)
    if tag_filtered {
        report["tag_filtered"] = json!(true);
    }
    report["next"] = json!(keys_next(queries, include_hidden, tag_filters));
    Ok((report, global_hits, global_omitted))
}

/// `--keys --lean`: one line per hit, `key id recorded_at_utc state conflict`, five
/// TAB-separated fields always and none empty (`-` for no state, `-` or `conflict` last). Then
/// status lines, which hold no TAB: `ledger absent`, or `no hits`, or one line per partial query
/// that has rows. The `next` line is last. Layer-1 rows never carry the layer-2
/// `stale: true` mark (visibility degrade, 2026-12-16), and `--lean` exists only with
/// `--keys`, so this renderer prints no stale suffix — the mark is JSON-only on layer-2
/// hits (wake lines carry their own ` [stale]`).
pub fn render_keys_lean(report: &Value) -> String {
    use crate::memory_tiers::lean_field;
    let mut out = String::new();
    for hit in report["hits"].as_array().into_iter().flatten() {
        let text = |name: &str| lean_field(hit.get(name).and_then(Value::as_str).unwrap_or(""));
        let conflict = if hit.get("conflict") == Some(&Value::Bool(true)) {
            "conflict"
        } else {
            "-"
        };
        // A global row's key field is prefixed `global:` so the scope survives lean's five
        // fields (#20 §4.1); project rows are unchanged.
        let key = if hit.get("scope").and_then(Value::as_str) == Some("global") {
            format!(
                "global:{}",
                hit.get("key").and_then(Value::as_str).unwrap_or("")
            )
        } else {
            hit.get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let fields = [
            lean_field(&key),
            text("id"),
            text("recorded_at_utc"),
            text("state"),
            conflict.to_string(),
        ];
        out.push_str(&fields.join("\t"));
        out.push('\n');
    }
    let no_hits = report["hits"].as_array().is_none_or(Vec::is_empty);
    if report["ledger_status"] == "absent" {
        out.push_str("ledger absent\n");
    } else if no_hits && report["tag_filtered"] == Value::Bool(true) {
        // 2b §4.2: a `--tag` miss says so, mechanically off the report's own field.
        out.push_str("no hits with tag filter\n");
    } else if no_hits {
        out.push_str("no hits\n");
    }
    for query in report["queries"].as_array().into_iter().flatten() {
        let has_rows = query["hits"].as_array().is_some_and(|h| !h.is_empty());
        if query["match_kind"] == "partial" && has_rows {
            let text = lean_field(query["query"].as_str().unwrap_or(""));
            out.push_str(&format!(
                "partial {}: no key held every term; these rows are candidates\n",
                shell_quote(&text)
            ));
        }
    }
    out.push_str(&lean_field(report["next"].as_str().unwrap_or("")));
    out.push('\n');
    out
}

/// `-f lean` on a content recall. The first line holds no TAB and counts every hit, so a reader who
/// cuts the output knows what was cut: `hits <n>`, then `; partial: ...` when no entry held every
/// term (one line per partial query with `--also`), or `no hits`, or `ledger absent`. Then one
/// line per hit of exactly seven TAB-separated fields, none empty: id8, key (`global:` prefixed for
/// a global lesson), UTC date, status, source, match, claim. The claim is whole and last, so
/// trimming a line's end never drops a warning. The `when_used` line is last.
pub fn render_recall_lean(report: &Value) -> String {
    use crate::memory_tiers::lean_field;
    const CANDIDATES: &str = "no entry held every term; these are candidates";
    let hits = report["hits"].as_array().map_or(&[][..], Vec::as_slice);
    let mut out = if report["ledger_status"] == "absent" && hits.is_empty() {
        "ledger absent".to_string()
    } else if hits.is_empty() {
        "no hits".to_string()
    } else {
        format!("hits {}", hits.len())
    };
    if !hits.is_empty() {
        if report["match"] == "partial" {
            out.push_str(&format!("; partial: {CANDIDATES}"));
        }
        if report["global_match_kind"] == "partial" {
            out.push_str("; global partial");
        }
    }
    if let Some(n) = report["global_omitted"].as_u64().filter(|n| *n > 0) {
        out.push_str(&format!("; {n} more global hits left out"));
    }
    out.push('\n');
    for (i, query) in report["queries"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let has_rows = query["hits"].as_array().is_some_and(|h| !h.is_empty());
        if query["match_kind"] == "partial" && has_rows {
            let text = lean_field(query["query"].as_str().unwrap_or(""));
            out.push_str(&format!(
                "q{i} partial {}: {CANDIDATES}\n",
                shell_quote(&text)
            ));
        }
    }
    for hit in hits {
        let text = |name: &str| hit[name].as_str().unwrap_or("");
        let key = if hit["scope"] == "global" {
            format!("global:{}", text("key"))
        } else {
            text("key").to_string()
        };
        let fields = [
            text("id").chars().take(8).collect(),
            key,
            text("recorded_at_utc").chars().take(10).collect(),
            recall_lean_status(hit),
            recall_lean_source(hit),
            recall_lean_match(hit),
            text("claim").to_string(),
        ];
        out.push_str(&fields.map(|field| lean_field(&field)).join("\t"));
        out.push('\n');
    }
    out.push_str(&render_miss_lean(&report["miss"]));
    if let Some(line) = report["when_used"].as_str() {
        out.push_str(&lean_field(line));
        out.push('\n');
    }
    out
}

/// Everything that qualifies a hit, comma-joined: its evidence status first, then what the JSON
/// says only by carrying a field.
fn recall_lean_status(hit: &Value) -> String {
    let text = |name: &str| hit[name].as_str();
    let mut marks: Vec<String> = text("evidence_status")
        .map(str::to_string)
        .into_iter()
        .collect();
    // `conflict` takes the place of the source check's own answer, which still matters.
    if text("evidence_status") == Some("conflict") {
        if let Some(line) = text("source_line_status").filter(|s| *s != "same_line") {
            marks.push(format!("line_{line}"));
        }
    }
    if hit["source_file_changed"] == true {
        marks.push("file_changed".into());
    }
    marks.extend(text("lifecycle").map(str::to_string));
    if hit["stale"] == true {
        marks.push("stale".into());
    }
    marks.extend(text("waiting_until").map(|date| format!("waiting_since={date}")));
    marks.extend(
        text("origin_project")
            .filter(|_| hit["scope"] == "global")
            .map(|origin| format!("from={}", origin_short(origin))),
    );
    marks.join(",")
}

/// `<file>:<line>` at the line the cited text sits on now, else the line it was recorded at.
fn recall_lean_source(hit: &Value) -> String {
    let line = hit["source_line_now"]
        .as_u64()
        .or_else(|| hit["source_line"].as_u64());
    match (hit["source"].as_str(), line) {
        (Some(source), Some(line)) => format!("{source}:{line}"),
        (Some(source), None) => source.to_string(),
        (None, _) => String::new(),
    }
}

/// `all`, or the terms a partial hit held; with `--also`, the queries that found it (`q0,q1`).
fn recall_lean_match(hit: &Value) -> String {
    if let Some(queries) = hit["matched_queries"].as_array() {
        let names: Vec<String> = queries.iter().map(|q| format!("q{q}")).collect();
        return names.join(",");
    }
    match hit["matched_terms"].as_array() {
        Some(terms) => {
            let terms: Vec<&str> = terms.iter().filter_map(Value::as_str).collect();
            terms.join(",")
        }
        None => "all".into(),
    }
}

/// What a search asks for: one or more queries over one haystack.
pub struct SearchRequest<'a> {
    pub queries: &'a [String],
    pub haystack: Haystack,
    pub include_hidden: bool,
    /// `--tag` filters (2b §4.1.3): they ride into every trip so the resend decision —
    /// gated stage 2 shipped only when stage 1 holds a usable full match — is computed on
    /// the tag-filtered visible set, not the raw one. The SQL itself never sees them
    /// (§4.1); the client filters again on the wide trip's rows.
    pub tags: &'a [crate::memory_lifecycle::TagFilter],
}

/// What a search read. `ledger` is the merged, subset-decoded union of every query's stage rows,
/// all of them active; `present`, `conflicts` (keys with two or more active ids, hidden ones
/// included) and `view`'s lifecycle rows were read over the whole ledger in the same snapshot.
/// `whole_searched` builds the same shape from the whole-ledger read, whose `ledger` holds every
/// entry, superseded ones included.
pub struct Searched {
    pub ledger: MemoryLedger,
    /// 2b §4.3 (rev2 B3): the tree statement's rows in their own subset-decoded ledger —
    /// ancestors, children and full supersession chains of the stage rows. Kept separate from
    /// `ledger` on purpose: a superseded ancestor fetched alone reads active in a merged
    /// subset, so tree rows must never enter selection. Display folds the union
    /// (`ledger` ∪ `tree`) into `display_view`; selection keeps seeing `view` over `ledger`.
    /// A whole-ledger `Searched` carries the whole ledger here too.
    pub tree: MemoryLedger,
    /// The display-only fold over `ledger` ∪ `tree` (2b §4.3): what `parent`/`children`/`path`
    /// decoration and the canonical-disagreement resend check read. On a whole-ledger
    /// `Searched` this is `view` itself.
    pub display_view: crate::memory_lifecycle::LifecycleView,
    pub present: bool,
    pub conflicts: BTreeSet<String>,
    pub view: crate::memory_lifecycle::LifecycleView,
    /// Entry id → the stored project of the row that supplied the winning body (2c §2.3
    /// threading, landed with the #20 t3 hit writer): a hit keys its use row by this project,
    /// never by the surfacing project.
    pub projects: HashMap<String, String>,
    pub unreadable: usize,
    pub trips: usize,
    /// The server's `rows_read` over every statement of every trip, the first included when a
    /// second replaced its answer; `None` when any statement's result did not report it.
    pub server_rows_read: Option<u64>,
}

/// What a search answered: its reading, or that the integrity screen returned a row and the
/// search cannot vouch for the ledger. A caller answers `Suspect` through the whole-ledger read,
/// which fails with today's message or, for a suspect that passes today's checks, answers as
/// today.
pub enum SearchOutcome {
    Searched(Box<Searched>),
    Suspect {
        /// Search trips spent before the screen spoke, the suspect one included.
        trips: usize,
        /// The server's `rows_read` over every statement of those trips; `None` when any
        /// statement's result did not report it.
        server_rows_read: Option<u64>,
    },
}

/// One snapshot read: decoded, or stopped at a screen that returned a row.
enum Trip {
    Read(Box<TripRead>),
    /// Nothing past the screen was decoded; `rows` counts the stage rows the trip returned.
    Suspect {
        rows: usize,
        server_rows_read: Option<u64>,
    },
}

/// One snapshot read, decoded; `resend` says the narrow form's answer cannot be trusted.
struct TripRead {
    searched: Searched,
    /// Stage rows the trip returned, before deduplication.
    rows: usize,
    resend: bool,
}

/// Two server counters summed, `None` when either is unknown (`server_rows_read`'s rule).
fn add_known(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    a.zip(b).map(|(a, b)| a.saturating_add(b))
}

/// Reads only the rows the queries can match, in one read transaction, and at most one more when
/// the first answer cannot be trusted: an entry the SQL's archived condition excluded is one the
/// fold shows, or a gated stage 2 stayed shut while the client's full match over the visible
/// stage-1 rows is empty. The second read has no archived condition and no gate, and replaces the
/// first entirely. A row from the integrity screen in either read stops the search with
/// `SearchOutcome::Suspect`.
pub fn search_with(
    ledger: &Ledger,
    project: &str,
    req: &SearchRequest,
    now_ns: i128,
) -> Result<SearchOutcome, LedgerError> {
    search_counted(ledger, project, req, now_ns).map(|(outcome, _)| outcome)
}

/// `search_with`, and the stage rows every trip returned.
fn search_counted(
    ledger: &Ledger,
    project: &str,
    req: &SearchRequest,
    now_ns: i128,
) -> Result<(SearchOutcome, usize), LedgerError> {
    let terms: Vec<QueryTerms> = req
        .queries
        .iter()
        .map(|q| query_terms(q, req.haystack))
        .collect();
    let first = match ledger.search_trip(project, req, &terms, true, now_ns)? {
        Trip::Read(read) => *read,
        Trip::Suspect {
            rows,
            server_rows_read,
        } => {
            let outcome = SearchOutcome::Suspect {
                trips: 1,
                server_rows_read,
            };
            return Ok((outcome, rows));
        }
    };
    if !first.resend {
        let mut searched = first.searched;
        searched.trips = 1;
        return Ok((SearchOutcome::Searched(Box::new(searched)), first.rows));
    }
    let first_server = first.searched.server_rows_read;
    match ledger.search_trip(project, req, &terms, false, now_ns)? {
        Trip::Read(second) => {
            let mut searched = second.searched;
            searched.trips = 2;
            searched.server_rows_read = add_known(first_server, searched.server_rows_read);
            Ok((
                SearchOutcome::Searched(Box::new(searched)),
                first.rows + second.rows,
            ))
        }
        Trip::Suspect {
            rows,
            server_rows_read,
        } => {
            let outcome = SearchOutcome::Suspect {
                trips: 2,
                server_rows_read: add_known(first_server, server_rows_read),
            };
            Ok((outcome, first.rows + rows))
        }
    }
}

/// The whole-ledger read in `Searched`'s shape, for `--also` and `--keys` after a suspect screen:
/// `read_with_lifecycle`'s ledger and errors, its lifecycle folded at `now_ns`, and the conflict
/// keys counted over its active entries as `recall_whole_with` counts them. `trips` and
/// `server_rows_read` are the search's before it, to which the whole read adds its own.
fn whole_searched(
    ledger: &Ledger,
    project: &str,
    now_ns: i128,
    trips: usize,
    server_rows_read: Option<u64>,
) -> Result<Searched, LedgerError> {
    let read = ledger.read_with_lifecycle_counted(project)?;
    let entries = read.ledger;
    let unreadable = read.rows.unreadable;
    let view = crate::memory_lifecycle::fold(&entries, read.rows.events, unreadable, now_ns, None);
    let conflicts: BTreeSet<String> = {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for entry in memory::active_entries(&entries) {
            *counts.entry(entry.key.as_str()).or_default() += 1;
        }
        counts
            .into_iter()
            .filter(|(_, n)| *n > 1)
            .map(|(key, _)| key.to_string())
            .collect()
    };
    Ok(Searched {
        present: !entries.entries.is_empty(),
        // The whole read already holds every row: the tree is the ledger itself (§4.3).
        tree: entries.clone(),
        display_view: view.clone(),
        ledger: entries,
        conflicts,
        projects: read.projects,
        view,
        unreadable,
        trips: trips + 1,
        server_rows_read: add_known(server_rows_read, read.server_rows_read),
    })
}

/// The longest server message a refused search statement carries, in bytes.
const STATEMENT_MESSAGE_MAX: usize = 300;

/// A search read's error: an SQL error at a numbered step names the statement and keeps the
/// server's text (every user term in the search SQL is a bound parameter, so that text quotes
/// only our SQL); any other error is its kind alone, as every other read reports it.
/// `read_snapshot` numbers `BEGIN` step 0, statement `i` step `i + 1`, then `COMMIT`, `ROLLBACK`
/// and the stream close.
fn refused_statement(
    e: &crate::remote::RemoteError,
    labels: &[(&'static str, Option<usize>)],
    trip: usize,
) -> LedgerError {
    let Some(step) = e.step.filter(|_| e.kind == ErrorKind::Sql) else {
        return LedgerError::Remote(e.kind);
    };
    let (statement, (statement_kind, query)) = match step {
        0 => (None, ("begin", None)),
        s if s <= labels.len() => (Some(s - 1), labels[s - 1]),
        s if s == labels.len() + 1 => (None, ("commit", None)),
        s if s == labels.len() + 2 => (None, ("rollback", None)),
        _ => (None, ("close", None)),
    };
    let mut message: String = e
        .server_message()
        .unwrap_or("(no server message)")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if message.len() > STATEMENT_MESSAGE_MAX {
        let mut end = STATEMENT_MESSAGE_MAX;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    LedgerError::RemoteStatement(StatementFailure {
        trip,
        statement,
        statement_kind,
        query,
        message,
    })
}

impl Ledger {
    /// One round trip. `narrow` is the first form: the archived condition in SQL (unless
    /// `include_hidden`), its exclusions returned for checking, and stage 2 gated unless a term is
    /// exempt. The wide form drops all three. A screen row stops it before any stage row is
    /// decoded (`Trip::Suspect`).
    fn search_trip(
        &self,
        project: &str,
        req: &SearchRequest,
        terms: &[QueryTerms],
        narrow: bool,
        now_ns: i128,
    ) -> Result<Trip, LedgerError> {
        let archived_in_sql = narrow && !req.include_hidden;
        let mut stmts: Vec<Stmt> = Vec::new();
        // Each result is named where its statement is pushed, so appending a statement can
        // never silently shift another's index.
        let mut push = |stmt: Stmt| {
            stmts.push(stmt);
            stmts.len() - 1
        };
        let count_at = push(memory_search::ledger_count(project));
        let conflicts_at = push(memory_search::conflict_keys(project));
        let screen_at = push(memory_search::integrity_screen(project));
        let lifecycle_at = push(memory_search::lifecycle_rows(project));
        let excluded_at = archived_in_sql.then(|| push(memory_search::archived_excluded(project)));
        let mut stages = Vec::with_capacity(terms.len());
        for t in terms {
            let q = StageQuery {
                terms: t,
                haystack: req.haystack,
                archived_in_sql,
                stage2: if narrow && !t.exempt {
                    Stage2::Gated
                } else {
                    Stage2::Ungated
                },
            };
            let first = push(memory_search::stage1(project, &q));
            let second = memory_search::stage2(project, &q).map(&mut push);
            let gated = second.is_some() && q.stage2 == Stage2::Gated;
            stages.push((first, second, gated));
        }
        // 2b §4.3: the tree statement rides every trip (zero rows while no `parent` events
        // exist). The wide second trip runs its ungated form.
        let tree_at = push(memory_search::tree(
            project,
            terms,
            req.haystack,
            archived_in_sql,
            !narrow,
        ));
        let mut labels: Vec<(&'static str, Option<usize>)> = vec![("", None); stmts.len()];
        labels[count_at].0 = "count";
        labels[conflicts_at].0 = "conflicts";
        labels[screen_at].0 = "screen";
        labels[lifecycle_at].0 = "lifecycle";
        if let Some(at) = excluded_at {
            labels[at].0 = "excluded";
        }
        for (query, (first, second, _)) in stages.iter().enumerate() {
            labels[*first] = ("stage1", Some(query));
            if let Some(at) = second {
                labels[*at] = ("stage2", Some(query));
            }
        }
        labels[tree_at] = ("tree", None);
        let trip = if narrow { 1 } else { 2 };
        let mut results = match self.db.read_snapshot(&stmts) {
            // A table is missing: create them all (not a search trip, so `trips` does not count
            // it), then read once more. A refused CREATE is reported as `create`.
            Err(e) if missing_table(&e) => {
                self.db.pipeline(&schema_stmts()).map_err(|mut e| {
                    // `pipeline` numbers statement `i` as step `i`; `refused_statement` reads
                    // a snapshot's numbering, where `BEGIN` is step 0. This pipeline has no
                    // COMMIT, so a step past the schema (the close) is not a statement.
                    e.step = e.step.filter(|s| *s < SCHEMA.len()).map(|s| s + 1);
                    refused_statement(&e, &[("create", None); SCHEMA.len()], trip)
                })?;
                self.db
                    .read_snapshot(&stmts)
                    .map_err(|e| refused_statement(&e, &labels, trip))?
            }
            other => other.map_err(|e| refused_statement(&e, &labels, trip))?,
        };
        // Defensive: `read_snapshot()` already guarantees one result per statement.
        if results.len() != stmts.len() {
            return Err(LedgerError::Message("missing remote memory result".into()));
        }
        let server_rows_read = server_rows_read(&results);

        // Every screen row is `(body, 1)`; any row means this read cannot vouch for the ledger.
        let screen = &results[screen_at].rows;
        if screen
            .iter()
            .any(|row| !matches!(row.as_slice(), [Cell::Text(_), Cell::Int(1)]))
        {
            return Err(LedgerError::Message("invalid remote memory row".into()));
        }
        if !screen.is_empty() {
            let rows = stages
                .iter()
                .map(|(first, second, _)| {
                    results[*first].rows.len() + second.map_or(0, |at| results[at].rows.len())
                })
                .sum();
            return Ok(Trip::Suspect {
                rows,
                server_rows_read,
            });
        }

        let present = match results[count_at].rows.first().and_then(|row| row.first()) {
            Some(Cell::Int(n)) => *n > 0,
            _ => return Err(LedgerError::Message("invalid remote memory count".into())),
        };
        // A key that is not text belongs to a row serde rejects, so it can name no decoded entry.
        let conflicts: BTreeSet<String> = results[conflicts_at]
            .rows
            .iter()
            .filter_map(|row| match row.first() {
                Some(Cell::Text(key)) => Some(key.clone()),
                _ => None,
            })
            .collect();
        let lifecycle = lifecycle_rows(std::mem::take(&mut results[lifecycle_at].rows));

        let mut rows = 0;
        let mut all_rows: Vec<(String, String)> = Vec::new();
        let mut first_bodies = Vec::with_capacity(stages.len());
        for (first, second, _) in &stages {
            let ones = stage_projected(&results[*first].rows)?;
            let twos = match second {
                Some(at) => stage_projected(&results[*at].rows)?,
                None => Vec::new(),
            };
            rows += ones.len() + twos.len();
            all_rows.extend(ones.iter().cloned());
            all_rows.extend(twos);
            first_bodies.push(
                ones.into_iter()
                    .map(|(_, body)| body)
                    .collect::<Vec<String>>(),
            );
        }
        let excluded = match excluded_at {
            Some(at) => stage_projected(&results[at].rows)?,
            None => Vec::new(),
        };
        // The subset ledger plus, per entry id, the stored project of the row that supplied
        // the winning body — `merge_projected_bodies`' dedup decides both (2c §2.3 threading).
        let subset = |rows: Vec<(String, String)>| -> Result<(MemoryLedger, HashMap<String, String>), LedgerError> {
            let merged = merge_projected_bodies(rows)
                .map_err(|message| LedgerError::Message(with_alias_hint(message)))?;
            let mut projects = HashMap::new();
            for (stored, body) in &merged {
                let entry: MemoryEntry = serde_json::from_str(body).map_err(|e| {
                    LedgerError::Message(with_alias_hint(format!(
                        "invalid remote memory row: {e}"
                    )))
                })?;
                projects.insert(entry.id, stored.clone());
            }
            let bodies: Vec<String> = merged.into_iter().map(|(_, body)| body).collect();
            let ledger = ledger_from_bodies(bodies, Scope::Subset)
                .map_err(|message| LedgerError::Message(with_alias_hint(message)))?;
            Ok((ledger, projects))
        };
        let (answer, answer_projects) = subset(all_rows.clone())?;
        // 2b §4.3: the tree rows in their own subset ledger, and the display ledger = answer
        // ∪ tree. Selection below never sees either; the display fold is a second read over
        // rows already in hand, which is what makes a superseded ancestor inactive there
        // (its full successor chain is present) instead of reading active alone.
        let tree_rows = stage_projected(&results[tree_at].rows)?;
        let (tree_ledger, _) = subset(tree_rows.clone())?;
        let mut display_rows = all_rows.clone();
        display_rows.extend(tree_rows.iter().cloned());
        let (display_ledger, _) = subset(display_rows)?;
        let display_events = lifecycle.events.clone();
        // The excluded entries are folded with the rest, so the check sees the states the
        // answer's fold would give them.
        let checked = if excluded.is_empty() {
            None
        } else {
            let mut union = all_rows;
            union.extend(excluded.iter().cloned());
            Some(subset(union)?.0)
        };
        let view = crate::memory_lifecycle::fold(
            checked.as_ref().unwrap_or(&answer),
            lifecycle.events,
            lifecycle.unreadable,
            now_ns,
            None,
        );
        // The display fold over answer ∪ tree (§4.3): same events, folded once more for
        // display only. It changes no answer the selection path gave.
        let display_view = crate::memory_lifecycle::fold(
            &display_ledger,
            display_events,
            lifecycle.unreadable,
            now_ns,
            None,
        );
        let hidden = |id: &str| view.state_of(id).is_some_and(|s| s.is_hidden());

        let mut resend = false;
        for (_, body) in &excluded {
            let entry: MemoryEntry = serde_json::from_str(body)
                .map_err(|e| LedgerError::Message(format!("invalid remote memory row: {e}")))?;
            resend |= !hidden(&entry.id);
        }
        for ((_, _, gated), (query, (t, ones))) in stages
            .iter()
            .zip(req.queries.iter().zip(terms.iter().zip(&first_bodies)))
        {
            if !gated || ones.is_empty() || t.terms.len() < 2 {
                continue;
            }
            let ids: BTreeSet<String> = ones
                .iter()
                .map(|body| serde_json::from_str::<MemoryEntry>(body).map(|e| e.id))
                .collect::<Result<_, _>>()
                .map_err(|e| LedgerError::Message(format!("invalid remote memory row: {e}")))?;
            // 2b §4.1.3 (rev2 B2): the tag filter cuts the visible set *before* this resend
            // decision, so stage-1 hits the tag excludes cannot keep a gated stage 2 shut
            // while a tagged partial candidate waits unfetched. With no `--tag` this is
            // the shipped decision, byte for byte (`tag_matches` is true on empty filters).
            let visible: Vec<MemoryEntry> = answer
                .entries
                .iter()
                .filter(|e| {
                    ids.contains(&e.id)
                        && (req.include_hidden || !hidden(&e.id))
                        && crate::memory_lifecycle::tag_matches(Some(&view), e, req.tags)
                })
                .cloned()
                .collect();
            let (selected, partial) = memory::recall_selection_in(query, &visible, req.haystack);
            resend |= partial || selected.is_empty();
        }
        // 2b §4.3: a stage row whose display walk stops at a declared parent neither the
        // answer nor the tree rows contain cannot be trusted (the SQL screen and the fold
        // disagreed, or the depth stop cut the chain) — the wide trip answers instead, with
        // the ungated tree. The wide trip itself never resends for this: at most two trips.
        if narrow {
            resend |= answer.entries.iter().any(|entry| {
                crate::memory_lifecycle::walk_stops_at_missing_parent(
                    &display_view,
                    &display_ledger,
                    &entry.id,
                )
            });
        }

        Ok(Trip::Read(Box::new(TripRead {
            searched: Searched {
                ledger: answer,
                tree: tree_ledger,
                display_view,
                present,
                conflicts,
                projects: answer_projects,
                unreadable: lifecycle.unreadable,
                view,
                trips: 0,
                server_rows_read,
            },
            rows,
            resend,
        })))
    }
}

/// The `(project, body)` pairs of stage rows: column 0 is the row's stored project, kept
/// beside the body so a hit can be keyed by its entry's own project (2c §2.3 threading).
fn stage_projected(rows: &[Vec<Cell>]) -> Result<Vec<(String, String)>, LedgerError> {
    rows.iter()
        .map(|row| match (row.first(), row.get(1)) {
            (Some(Cell::Text(project)), Some(Cell::Text(body))) => {
                Ok((project.clone(), body.clone()))
            }
            _ => Err(LedgerError::Message("invalid remote memory row".into())),
        })
        .collect()
}

/// The ids and partial flag recall would print over `ledger`'s active entries, hidden ones left
/// out unless `include_hidden`. `scores` is explicit-recall strength ordering (2c §4.2 as
/// amended 2026-12-15); `None` is the pre-amendment order. `stale_ids` is the visibility
/// degrade (2026-12-16): the long-quiet-expired ids demoted within their tier; `None` is
/// the undegraded order.
fn select_visible(
    query: &str,
    ledger: &MemoryLedger,
    view: &crate::memory_lifecycle::LifecycleView,
    include_hidden: bool,
    tag_filters: &[crate::memory_lifecycle::TagFilter],
    scores: Option<&HashMap<String, f64>>,
    stale_ids: Option<&std::collections::HashSet<String>>,
) -> (Vec<String>, bool) {
    let visible: Vec<MemoryEntry> = memory::active_entries(ledger)
        .into_iter()
        .filter(|e| {
            (include_hidden || !view.state_of(&e.id).is_some_and(|s| s.is_hidden()))
                && crate::memory_lifecycle::tag_matches(Some(view), e, tag_filters)
        })
        .cloned()
        .collect();
    memory::recall_selection_in_scored_stale(query, &visible, Haystack::KeyClaim, scores, stale_ids)
}

/// One hit's 2b display decoration (2b t6, §4.4): what `decorate_hits` filled for the hit —
/// the effective parent's key, the visible-children count and the layer-1 ancestor path. Aligned
/// with `Selection::ids`; the replay grades it beside the ids so a tree statement that fetched
/// the wrong rows cannot hide behind a matching selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HitDisplay {
    pub parent: Option<String>,
    pub children: Option<usize>,
    pub path: Option<String>,
}

/// The decoration of `ids` (in order) over `display`/`view`, computed by the shipped
/// `decorate_hits` over bare hits built from `pool`'s entries — no source checks, exactly as
/// the selectors themselves run. An id the pool lacks is dropped from the result, so a result
/// shorter than `ids` names a selector bug rather than hiding one.
fn selection_display(
    ids: &[String],
    pool: &MemoryLedger,
    display: &MemoryLedger,
    view: &crate::memory_lifecycle::LifecycleView,
) -> Vec<HitDisplay> {
    let by_id: HashMap<&str, &MemoryEntry> = pool
        .entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let hits: Vec<memory::MemoryHit> = ids
        .iter()
        .filter_map(|id| {
            by_id.get(id.as_str()).map(|entry| memory::MemoryHit {
                entry: (*entry).clone(),
                matched_terms: None,
                evidence_status: String::new(),
                source_file_changed: None,
                source_line_status: None,
                source_line_now: None,
                lifecycle: None,
                scope: None,
                origin_project: None,
                tags: None,
                parent: None,
                children: None,
                path: None,
                waiting_until: None,
                stale: false,
            })
        })
        .collect();
    let mut recall = MemoryRecall {
        ledger_status: String::new(),
        sync_status: None,
        match_kind: None,
        hits,
        lifecycle_unreadable: None,
        lifecycle_hint: None,
        global_match_kind: None,
        global_omitted: None,
    };
    decorate_hits(&mut recall, display, view);
    recall
        .hits
        .into_iter()
        .map(|hit| HitDisplay {
            parent: hit.parent,
            children: hit.children,
            path: hit.path,
        })
        .collect()
}

/// One query's selection as recall would print it, with no root and no source checks, and what
/// reading it cost. The eval's unit of comparison.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    /// Ids in output order.
    pub ids: Vec<String>,
    /// `HitDisplay`s aligned with `ids` (2b t6): the shipped tree decoration of each hit.
    pub display: Vec<HitDisplay>,
    /// Recall's partial flag: no entry matched every term.
    pub partial: bool,
    /// Memory rows the read returned, summed over trips, before deduplication: the search's stage
    /// rows, the whole read's `project_memory` rows, or both when a suspect screen sent the search
    /// to the whole read.
    pub rows: usize,
    /// Logical round trips; a Busy retry inside one is not counted. The whole read takes one.
    pub trips: usize,
    /// The server's `rows_read` over every statement of every trip; `None` when any statement's
    /// result did not report it.
    pub server_rows_read: Option<u64>,
}

/// Recall's selection over the whole ledger, read as `recall_whole_with` reads it. The eval's
/// baseline.
pub fn select_whole_with(
    ledger: &Ledger,
    project: &str,
    query: &str,
    include_hidden: bool,
    tags: &[crate::memory_lifecycle::TagFilter],
    now_ns: i128,
) -> Result<Selection, LedgerError> {
    select_whole_impl(
        ledger,
        project,
        query,
        include_hidden,
        tags,
        now_ns,
        None,
        None,
    )
}

/// `select_whole_with` under explicit-recall strength ordering (2c §4.2 as amended
/// 2026-12-15): `scores` (from `project_strength_scores`) orders the selection exactly as
/// shipped recall orders it. The selector reads nothing extra — the caller's score read is
/// outside its trips/rows accounting, in the replay and in shipped recall alike.
pub fn select_whole_scored_with(
    ledger: &Ledger,
    project: &str,
    query: &str,
    include_hidden: bool,
    tags: &[crate::memory_lifecycle::TagFilter],
    now_ns: i128,
    scores: &HashMap<String, f64>,
) -> Result<Selection, LedgerError> {
    select_whole_impl(
        ledger,
        project,
        query,
        include_hidden,
        tags,
        now_ns,
        Some(scores),
        None,
    )
}

/// `select_whole_scored_with` under the visibility degrade (2026-12-16): `stale_ids`
/// (from `project_strength_and_stale`) demotes the long-quiet-expired ids within their tier
/// exactly as shipped recall does. The selector reads nothing extra for either map.
#[allow(clippy::too_many_arguments)]
pub fn select_whole_scored_stale_with(
    ledger: &Ledger,
    project: &str,
    query: &str,
    include_hidden: bool,
    tags: &[crate::memory_lifecycle::TagFilter],
    now_ns: i128,
    scores: &HashMap<String, f64>,
    stale_ids: &std::collections::HashSet<String>,
) -> Result<Selection, LedgerError> {
    select_whole_impl(
        ledger,
        project,
        query,
        include_hidden,
        tags,
        now_ns,
        Some(scores),
        Some(stale_ids),
    )
}

#[allow(clippy::too_many_arguments)]
fn select_whole_impl(
    ledger: &Ledger,
    project: &str,
    query: &str,
    include_hidden: bool,
    tags: &[crate::memory_lifecycle::TagFilter],
    now_ns: i128,
    scores: Option<&HashMap<String, f64>>,
    stale_ids: Option<&std::collections::HashSet<String>>,
) -> Result<Selection, LedgerError> {
    let WholeRead {
        ledger: entries,
        rows,
        memory_rows,
        server_rows_read,
        projects: _,
    } = ledger.read_with_lifecycle_counted(project)?;
    let view = crate::memory_lifecycle::fold(&entries, rows.events, rows.unreadable, now_ns, None);
    let (ids, partial) = select_visible(
        query,
        &entries,
        &view,
        include_hidden,
        tags,
        scores,
        stale_ids,
    );
    let display = selection_display(&ids, &entries, &entries, &view);
    Ok(Selection {
        ids,
        display,
        partial,
        rows: memory_rows,
        trips: 1,
        server_rows_read,
    })
}

/// `select_whole_with` through `search_with`, or through the whole read for a query past the
/// term cap or after a suspect screen (its trips, rows and counter added to the search's), as
/// `recall_all_with` answers it.
pub fn select_search_with(
    ledger: &Ledger,
    project: &str,
    query: &str,
    include_hidden: bool,
    tags: &[crate::memory_lifecycle::TagFilter],
    now_ns: i128,
) -> Result<Selection, LedgerError> {
    select_search_impl(
        ledger,
        project,
        query,
        include_hidden,
        tags,
        now_ns,
        None,
        None,
    )
}

/// `select_search_with` under explicit-recall strength ordering (2c §4.2 as amended
/// 2026-12-15): the twin of `select_whole_scored_with` on the search path, suspect-screen
/// fallback included (the whole read it falls back to is scored by the same map).
pub fn select_search_scored_with(
    ledger: &Ledger,
    project: &str,
    query: &str,
    include_hidden: bool,
    tags: &[crate::memory_lifecycle::TagFilter],
    now_ns: i128,
    scores: &HashMap<String, f64>,
) -> Result<Selection, LedgerError> {
    select_search_impl(
        ledger,
        project,
        query,
        include_hidden,
        tags,
        now_ns,
        Some(scores),
        None,
    )
}

/// `select_search_scored_with` under the visibility degrade (2026-12-16): the twin of
/// `select_whole_scored_stale_with` on the search path, suspect-screen fallback included
/// (the whole read it falls back to is demoted by the same set).
#[allow(clippy::too_many_arguments)]
pub fn select_search_scored_stale_with(
    ledger: &Ledger,
    project: &str,
    query: &str,
    include_hidden: bool,
    tags: &[crate::memory_lifecycle::TagFilter],
    now_ns: i128,
    scores: &HashMap<String, f64>,
    stale_ids: &std::collections::HashSet<String>,
) -> Result<Selection, LedgerError> {
    select_search_impl(
        ledger,
        project,
        query,
        include_hidden,
        tags,
        now_ns,
        Some(scores),
        Some(stale_ids),
    )
}

#[allow(clippy::too_many_arguments)]
fn select_search_impl(
    ledger: &Ledger,
    project: &str,
    query: &str,
    include_hidden: bool,
    tags: &[crate::memory_lifecycle::TagFilter],
    now_ns: i128,
    scores: Option<&HashMap<String, f64>>,
    stale_ids: Option<&std::collections::HashSet<String>>,
) -> Result<Selection, LedgerError> {
    if query.split_whitespace().count() > memory_search::MAX_QUERY_TERMS {
        return select_whole_impl(
            ledger,
            project,
            query,
            include_hidden,
            tags,
            now_ns,
            scores,
            stale_ids,
        );
    }
    let queries = [query.to_string()];
    let req = SearchRequest {
        queries: &queries,
        haystack: Haystack::KeyClaim,
        include_hidden,
        tags,
    };
    let (outcome, rows) = search_counted(ledger, project, &req, now_ns)?;
    let searched = match outcome {
        SearchOutcome::Searched(searched) => *searched,
        SearchOutcome::Suspect {
            trips,
            server_rows_read,
        } => {
            let whole = select_whole_impl(
                ledger,
                project,
                query,
                include_hidden,
                tags,
                now_ns,
                scores,
                stale_ids,
            )?;
            return Ok(Selection {
                rows: rows + whole.rows,
                trips: trips + whole.trips,
                server_rows_read: add_known(server_rows_read, whole.server_rows_read),
                ..whole
            });
        }
    };
    let (ids, partial) = select_visible(
        query,
        &searched.ledger,
        &searched.view,
        include_hidden,
        tags,
        scores,
        stale_ids,
    );
    // 2b t6 (§4.4): the hits' decoration over the display fold (answer ∪ tree), through the
    // same `decorate_hits` recall ships — the replay grades what ships, tree rows included.
    let display = selection_display(
        &ids,
        &searched.ledger,
        &display_union(&searched),
        &searched.display_view,
    );
    Ok(Selection {
        ids,
        display,
        partial,
        rows,
        trips: searched.trips,
        server_rows_read: searched.server_rows_read,
    })
}

/// `cort memory list`: every active entry, hidden ones included and labelled. A disabled project
/// is listed exactly as phase 0 did (`epoch` or today's local midnight); an enabled one speaks in
/// lifecycle states, folded with its own epoch -- or with `epoch` when given, events still applied.
pub fn list_report_with(
    root: &Path,
    ledger: &Ledger,
    epoch: Option<(String, i128)>,
    now_ns: i128,
) -> Result<crate::memory_tiers::Report, LedgerError> {
    use crate::memory_tiers::{build, default_epoch};
    let project = project(root)?;
    let (data, rows) = ledger.read_with_lifecycle(&project)?;
    let unreadable = rows.unreadable;
    let present = !data.entries.is_empty();
    let real = crate::memory_lifecycle::fold(&data, rows.events.clone(), unreadable, now_ns, None);
    let recall =
        memory::recall_ledger_view(root, "", &data, present, None, Some(&real), true, None);
    let (label, epoch_ns, view) = match (epoch, real.enabled) {
        (Some((label, ns)), false) => (label, ns, None),
        (None, false) => {
            let (label, ns) = default_epoch(now_ns).map_err(LedgerError::Message)?;
            (label, ns, None)
        }
        (Some((label, ns)), true) => {
            let view =
                crate::memory_lifecycle::fold(&data, rows.events, unreadable, now_ns, Some(ns));
            (label, ns, Some(view))
        }
        (None, true) => {
            let ns = real
                .epoch_ns
                .ok_or_else(|| LedgerError::Message("lifecycle epoch missing".into()))?;
            // The label is the local date, as phase 0 and `--epoch` give it.
            let label = crate::memory_tiers::local_date_of(ns).ok_or_else(|| {
                LedgerError::Message(
                    "memory_list_epoch_unresolved: local time zone unavailable; pass --epoch YYYY-MM-DD"
                        .into(),
                )
            })?;
            (label, ns, Some(real))
        }
    };
    let mut report = build(&project, &label, epoch_ns, now_ns, &recall, view.as_ref())
        .with_lifecycle_unreadable(unreadable);
    // t5 (§4.2/§11): on a lifecycle-enabled list — the real epoch, or `--epoch`'s
    // override fold, whose events still apply — each listed non-hidden entry carries its
    // display-only strength. Scores are computed at `now_ns` whoever supplied the epoch:
    // `--epoch` places tiers, it does not time-travel the trail. Hidden entries are not
    // scored (§6.3: their trail is kept but inert) and so are not read either.
    // Bounded read (§7.2's time-due bound, list form): only the listed entries' ids go
    // into the `entry IN (…)` read, chunked inside `read_use_rows` — never a use-table
    // scan. §3's list posture: a failed use read strips the score fields and reports
    // `use_unreadable=<listed entries>`; the listing itself never fails for use rows.
    // Ordering is untouched: `build` sorted by recorded_at before any score existed,
    // and scores attach afterwards, consulted by no sort, filter or placement (A3).
    if let Some(view) = &view {
        let listed: Vec<&MemoryEntry> = recall
            .hits
            .iter()
            .map(|hit| &hit.entry)
            .filter(|entry| {
                view.entries
                    .get(&entry.id)
                    .is_some_and(|state| !state.state.is_hidden())
            })
            .collect();
        let ids: Vec<String> = listed.iter().map(|entry| entry.id.clone()).collect();
        report = match ledger.read_use_rows(&ids) {
            Ok(raw) => {
                let refs: Vec<crate::memory_strength::UseRow<'_>> = raw
                    .iter()
                    .map(|(entry, day, kind)| crate::memory_strength::UseRow { entry, day, kind })
                    .collect();
                let (decoded, use_unreadable) = crate::memory_strength::decode_use_rows(&refs);
                let mut trails: HashMap<String, Vec<crate::memory_strength::DecodedUse>> =
                    HashMap::new();
                for row in decoded {
                    trails.entry(row.entry.clone()).or_default().push(row);
                }
                let empty: Vec<crate::memory_strength::DecodedUse> = Vec::new();
                let mut scores = HashMap::new();
                for entry in &listed {
                    let trail = trails.get(&entry.id).unwrap_or(&empty);
                    let scored = crate::memory_strength::strength(trail, now_ns);
                    let last_activity_ns = view.entries.get(&entry.id).and_then(|state| {
                        crate::memory_strength::last_activity(entry, state, trail, now_ns)
                    });
                    scores.insert(
                        entry.id.clone(),
                        crate::memory_tiers::ScoreFields {
                            score: scored.score,
                            last_activity_ns,
                            last_use_ns: scored.last_use_ns,
                            last_hit_ns: scored.last_hit_ns,
                        },
                    );
                }
                report.with_scores(Some(scores), use_unreadable)
            }
            Err(_) => report.with_scores(None, listed.len()),
        };
    }
    Ok(report)
}

fn conflicts(ledger: &MemoryLedger) -> Vec<MemoryConflict> {
    let mut by_key = std::collections::BTreeMap::<String, Vec<String>>::new();
    for entry in memory::active_entries(ledger) {
        by_key
            .entry(entry.key.clone())
            .or_default()
            .push(entry.id.clone());
    }
    by_key
        .into_iter()
        .filter(|(_, ids)| ids.len() > 1)
        .map(|(key, active_ids)| MemoryConflict { key, active_ids })
        .collect()
}

pub fn status(root: &Path) -> Result<MemoryStatus, LedgerError> {
    let config = config()?;
    let ledger = Ledger::open()?;
    status_with(root, &ledger, &config.url)
}

#[derive(Debug, Clone)]
pub enum AliasFrom {
    Remote(String),
    Project(String),
}

impl AliasFrom {
    fn id(self) -> String {
        match self {
            Self::Remote(remote) => digest(&normalize_remote(&remote)),
            Self::Project(id) => id,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AliasOutcome {
    pub outcome: &'static str,
    pub old_project: String,
    pub current_project: String,
    pub compatibility_note: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AliasRow {
    pub old_project: String,
    pub new_project: String,
    pub created_at: String,
    pub machine: String,
}

/// The raw row count of each table the alias snapshot reads, over the component (#33): the
/// conditional remove DELETE compares each one with what it sees when the statement runs, so a
/// write that landed after this read leaves the edge untouched. `lifecycle` counts every raw
/// row, including the ones the snapshot's decoding skips as undecodable.
#[derive(Debug, Default)]
struct AliasCounts {
    aliases: u64,
    bodies: u64,
    questions: u64,
    reminders: u64,
    handoffs: u64,
    roles: u64,
    wake_checks: u64,
    lifecycle: u64,
}

#[derive(Debug, Serialize)]
pub struct AliasProject {
    pub project_id: String,
    pub row_count: usize,
}

#[derive(Debug, Serialize)]
pub struct AliasList {
    pub aliases: Vec<AliasRow>,
    pub projects: Vec<AliasProject>,
}

struct AliasSnapshot {
    aliases: Vec<AliasRow>,
    bodies: Vec<(String, MemoryEntry)>,
    questions: Vec<(String, QuestionEvent)>,
    reminders: Vec<(String, ReminderEvent)>,
    handoffs: Vec<(String, crate::handoff::HandoffEvent)>,
    roles: Vec<(String, crate::role::RoleEvent)>,
    wake_checks: Vec<(String, crate::wake_check::WakeCheckEvent)>,
    /// Decodable lifecycle events with the project each is filed under; a row that does not
    /// decode is skipped here exactly as the folding read skips it.
    lifecycle: Vec<(String, crate::memory_lifecycle::LifecycleEvent)>,
    ids: Vec<String>,
    counts: AliasCounts,
}

impl Ledger {
    fn alias_snapshot(&self, project: &str) -> Result<AliasSnapshot, LedgerError> {
        let aliases_sql = format!("SELECT old_project, new_project, created_at, machine FROM project_aliases WHERE old_project IN ({COMPONENT})");
        let bodies_sql =
            format!("SELECT project, body FROM project_memory WHERE project IN ({COMPONENT})");
        let questions_sql =
            format!("SELECT project, body FROM project_questions WHERE project IN ({COMPONENT})");
        let reminders_sql =
            format!("SELECT project, body FROM project_reminders WHERE project IN ({COMPONENT})");
        let handoffs_sql =
            format!("SELECT project, body FROM project_handoffs WHERE project IN ({COMPONENT})");
        let roles_sql =
            format!("SELECT project, body FROM project_roles WHERE project IN ({COMPONENT})");
        let wake_checks_sql =
            format!("SELECT project, body FROM project_wake_checks WHERE project IN ({COMPONENT})");
        let lifecycle_sql = format!(
            "SELECT project, body FROM project_memory_lifecycle WHERE project IN ({COMPONENT})"
        );
        let arg = || vec![Cell::Text(project.into())];
        // Each result is named where its statement is pushed, so appending a statement can
        // never silently shift another's index.
        let mut stmts = Vec::new();
        let ids_at = stmts.len();
        stmts.push(Stmt::new(COMPONENT, arg()));
        let aliases_at = stmts.len();
        stmts.push(Stmt::new(aliases_sql, arg()));
        let bodies_at = stmts.len();
        stmts.push(Stmt::new(bodies_sql, arg()));
        let questions_at = stmts.len();
        stmts.push(Stmt::new(questions_sql, arg()));
        let reminders_at = stmts.len();
        stmts.push(Stmt::new(reminders_sql, arg()));
        let handoffs_at = stmts.len();
        stmts.push(Stmt::new(handoffs_sql, arg()));
        let roles_at = stmts.len();
        stmts.push(Stmt::new(roles_sql, arg()));
        let wake_checks_at = stmts.len();
        stmts.push(Stmt::new(wake_checks_sql, arg()));
        let lifecycle_at = stmts.len();
        stmts.push(Stmt::new(lifecycle_sql, arg()));
        let results =
            pipeline_provisioned(&self.db, &stmts).map_err(|e| LedgerError::Remote(e.kind))?;
        let result = |at: usize| {
            results
                .get(at)
                .ok_or_else(|| LedgerError::Message("missing remote alias result".into()))
        };
        let text = |row: &[Cell], index| match row.get(index) {
            Some(Cell::Text(value)) => Ok(value.clone()),
            _ => Err(LedgerError::Message("invalid remote alias row".into())),
        };
        let mut ids = result(ids_at)?
            .rows
            .iter()
            .map(|row| text(row, 0))
            .collect::<Result<Vec<_>, _>>()?;
        ids.sort();
        let mut aliases = result(aliases_at)?
            .rows
            .iter()
            .map(|row| {
                Ok(AliasRow {
                    old_project: text(row, 0)?,
                    new_project: text(row, 1)?,
                    created_at: text(row, 2)?,
                    machine: text(row, 3)?,
                })
            })
            .collect::<Result<Vec<_>, LedgerError>>()?;
        aliases.sort_by(|a, b| {
            (&a.old_project, &a.new_project).cmp(&(&b.old_project, &b.new_project))
        });
        let bodies = result(bodies_at)?
            .rows
            .iter()
            .map(|row| {
                let body = text(row, 1)?;
                let entry = serde_json::from_str(&body)
                    .map_err(|e| LedgerError::Message(format!("invalid remote memory row: {e}")))?;
                Ok((text(row, 0)?, entry))
            })
            .collect::<Result<Vec<_>, LedgerError>>()?;
        let questions = result(questions_at)?
            .rows
            .iter()
            .map(|row| {
                let body = text(row, 1)?;
                let event = crate::question::parse_event(&body).map_err(|e| {
                    LedgerError::Message(format!("invalid remote question row: {e}"))
                })?;
                Ok((text(row, 0)?, event))
            })
            .collect::<Result<Vec<_>, LedgerError>>()?;
        let reminders = result(reminders_at)?
            .rows
            .iter()
            .map(|row| {
                let body = text(row, 1)?;
                let event = crate::remind::parse_event(&body).map_err(|e| {
                    LedgerError::Message(format!("invalid remote reminder row: {e}"))
                })?;
                Ok((text(row, 0)?, event))
            })
            .collect::<Result<Vec<_>, LedgerError>>()?;
        let handoffs = result(handoffs_at)?
            .rows
            .iter()
            .map(|row| {
                let body = text(row, 1)?;
                let event = crate::handoff::parse_event(&body).map_err(|e| {
                    LedgerError::Message(format!("invalid remote handoff row: {e}"))
                })?;
                Ok((text(row, 0)?, event))
            })
            .collect::<Result<Vec<_>, LedgerError>>()?;
        let roles = result(roles_at)?
            .rows
            .iter()
            .map(|row| {
                let body = text(row, 1)?;
                let event = crate::role::parse_event(&body)
                    .map_err(|e| LedgerError::Message(format!("invalid remote role row: {e}")))?;
                Ok((text(row, 0)?, event))
            })
            .collect::<Result<Vec<_>, LedgerError>>()?;
        let wake_checks = result(wake_checks_at)?
            .rows
            .iter()
            .map(|row| {
                let body = text(row, 1)?;
                let event = crate::wake_check::parse_event(&body).map_err(|e| {
                    LedgerError::Message(format!("invalid remote wake check row: {e}"))
                })?;
                Ok((text(row, 0)?, event))
            })
            .collect::<Result<Vec<_>, LedgerError>>()?;
        let mut lifecycle = Vec::new();
        for row in &result(lifecycle_at)?.rows {
            let project = text(row, 0)?;
            // Deliberately not an error (unlike a reminder row): the fold never applies a row
            // that does not decode, so it can neither hold an id in place nor separate one, and
            // a bad row must not block linking or unlinking a project.
            if let Some(Cell::Text(body)) = row.get(1) {
                let (events, _unreadable) =
                    crate::memory_lifecycle::decode_rows(std::slice::from_ref(body));
                lifecycle.extend(events.into_iter().map(|event| (project.clone(), event)));
            }
        }
        // The raw counts (#33), taken before any decoding above: the remove DELETE's guard
        // compares them with what the server holds when the statement runs.
        let counts = AliasCounts {
            aliases: result(aliases_at)?.rows.len() as u64,
            bodies: result(bodies_at)?.rows.len() as u64,
            questions: result(questions_at)?.rows.len() as u64,
            reminders: result(reminders_at)?.rows.len() as u64,
            handoffs: result(handoffs_at)?.rows.len() as u64,
            roles: result(roles_at)?.rows.len() as u64,
            wake_checks: result(wake_checks_at)?.rows.len() as u64,
            lifecycle: result(lifecycle_at)?.rows.len() as u64,
        };
        Ok(AliasSnapshot {
            aliases,
            bodies,
            questions,
            reminders,
            handoffs,
            roles,
            wake_checks,
            lifecycle,
            ids,
            counts,
        })
    }

    /// The alias add's write: `true` when this statement inserted the row, `false` when the
    /// pair was already linked. The remove writes through [`Self::alias_remove_edge`] instead.
    fn alias_write(
        &self,
        sql: &str,
        old: &str,
        current: &str,
        args: Vec<Cell>,
        expected_count: u64,
    ) -> Result<bool, LedgerError> {
        match execute_provisioned(&self.db, sql, args) {
            Ok(result) if result.affected_row_count == expected_count => Ok(true),
            // The guarded insert wrote nothing: already linked, or a race this answer cannot name.
            Ok(result) if result.affected_row_count == 0 => {
                match self.db.execute(PAIR_SQL, pair_args(old, current)) {
                    Ok(result) if !result.rows.is_empty() => Ok(false),
                    Ok(_) => Err(LedgerError::Message(
                        "alias is not linked or changed concurrently".into(),
                    )),
                    Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
                }
            }
            Ok(_) => Err(LedgerError::Message(
                "alias is not linked or changed concurrently".into(),
            )),
            // A lost reply after the insert: the pair's presence is the one fact that settles it.
            Err(error) if outcome_unknown(&error) => {
                match self.db.execute(PAIR_SQL, pair_args(old, current)) {
                    Ok(result) if !result.rows.is_empty() => Ok(true),
                    Ok(_) => Err(LedgerError::NotRecorded { kind: error.kind }),
                    Err(_) => Err(LedgerError::OutcomeUnknown {
                        id: old.into(),
                        key: None,
                        kind: error.kind,
                    }),
                }
            }
            Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
        }
    }

    /// The conditional remove DELETE (#33): one statement that unlinks the pair only while
    /// the component is exactly what the snapshot saw (see [`alias_remove_sql`]), so a write
    /// that landed between the read and the statement leaves the edge in place instead of
    /// splitting a live reference off the component. Whatever the statement or the network
    /// could not say still settles by the one fact that decides the outcome: whether any row
    /// links the pair.
    fn alias_remove_edge(
        &self,
        old: &str,
        current: &str,
        edges: &[(String, String)],
        args: Vec<Cell>,
        expected_count: u64,
    ) -> Result<AliasEdge, LedgerError> {
        match execute_provisioned(&self.db, &alias_remove_sql(edges), args) {
            Ok(result) if result.affected_row_count == expected_count => Ok(AliasEdge::Gone),
            // Zero rows deleted -- the guard refused, or the pair was already gone: nothing
            // this statement did can be half-known, so a failed follow-up read stays
            // `NotRecorded` and a present pair goes back to the bounded retry.
            Ok(result) if result.affected_row_count == 0 => {
                match self.db.execute(PAIR_SQL, pair_args(old, current)) {
                    Ok(result) if result.rows.is_empty() => Ok(AliasEdge::Gone),
                    Ok(_) => Ok(AliasEdge::StillLinked),
                    Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
                }
            }
            // A positive count that differs from the snapshot's: the statement deleted
            // something, so a follow-up read that cannot say what is left is an unknown
            // outcome, never "not recorded".
            Ok(_) => match self.db.execute(PAIR_SQL, pair_args(old, current)) {
                Ok(result) if result.rows.is_empty() => Ok(AliasEdge::Gone),
                Ok(_) => Ok(AliasEdge::StillLinked),
                Err(error) => Err(LedgerError::OutcomeUnknown {
                    id: old.into(),
                    key: None,
                    kind: error.kind,
                }),
            },
            // A lost reply after the DELETE may have committed: still success when the edge is
            // gone; with the edge still linked the DELETE deleted nothing -- it only ever
            // deletes pair rows -- so the bounded retry checks again.
            Err(error) if outcome_unknown(&error) => {
                match self.db.execute(PAIR_SQL, pair_args(old, current)) {
                    Ok(result) if result.rows.is_empty() => Ok(AliasEdge::Gone),
                    Ok(_) => Ok(AliasEdge::StillLinked),
                    Err(_) => Err(LedgerError::OutcomeUnknown {
                        id: old.into(),
                        key: None,
                        kind: error.kind,
                    }),
                }
            }
            Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
        }
    }
}

const ALIAS_INSERT: &str = "INSERT INTO project_aliases (old_project, new_project, created_at, machine) SELECT ?, ?, ?, ? WHERE NOT EXISTS (SELECT 1 FROM project_aliases WHERE (old_project = ? AND new_project = ?) OR (old_project = ? AND new_project = ?))";
const ALIAS_EMPTY: &str = "old project component has no memory, question or reminder rows and no role, handoff, wake check or lifecycle events; the URL may be wrong. Use --from-project with the id cort memory status printed before the rename";
const ALIAS_COMPATIBILITY: &str =
    "Old binaries see only their own project id; cross-id corrections wait for them to upgrade.";
/// Whether the two ids are linked, in either direction.
const PAIR_SQL: &str = "SELECT 1 FROM project_aliases WHERE (old_project = ? AND new_project = ?) OR (old_project = ? AND new_project = ?)";

fn pair_args(old: &str, current: &str) -> Vec<Cell> {
    vec![
        Cell::Text(old.into()),
        Cell::Text(current.into()),
        Cell::Text(current.into()),
        Cell::Text(old.into()),
    ]
}

/// Whether `edge` is the `old`–`current` row, in either direction.
fn alias_is_edge(edge: &AliasRow, old: &str, current: &str) -> bool {
    (edge.old_project == old && edge.new_project == current)
        || (edge.old_project == current && edge.new_project == old)
}

/// What the conditional alias-remove DELETE left behind (#33).
#[derive(Debug, PartialEq, Eq)]
enum AliasEdge {
    /// No row links the two ids any more: this statement deleted it, another machine removed
    /// it first, or a lost reply's DELETE committed -- the caller's goal holds either way.
    Gone,
    /// The statement deleted nothing and the pair is still linked: another machine wrote to
    /// the linked projects between the caller's snapshot and the statement.
    StillLinked,
}

/// The conditional remove DELETE (#33): one statement, over the same component CTE the
/// snapshot read (`COMPONENT_CTE`, seeded with the current id), that unlinks the pair only
/// while the component is exactly what the snapshot saw. The aliases guard is two conditions
/// over the component's rows, the pair's own left out: they number the snapshot's rows, and
/// none of them lies outside the snapshot's edge list (`edges`, bound as parameters -- never
/// spliced; the empty list means no such row may exist at all). A count another machine kept
/// equal by removing one edge and adding another cannot then hide the new edge behind it.
/// With the edges pinned and the other seven tables insert-only -- no statement in this
/// codebase deletes or updates their rows; this DELETE is the one deletion -- equal counts
/// mean equal rows, so nothing that landed after the snapshot can ride the unlink across.
/// The lifecycle count is raw, including the rows the snapshot's decoding skips as
/// undecodable.
fn alias_remove_sql(edges: &[(String, String)]) -> String {
    let mut sql = format!(
        "WITH RECURSIVE {COMPONENT_CTE} DELETE FROM project_aliases WHERE ((old_project = ? AND new_project = ?) OR (old_project = ? AND new_project = ?)) AND (SELECT COUNT(*) FROM project_aliases WHERE old_project IN (SELECT p FROM proj) AND NOT ((old_project = ? AND new_project = ?) OR (old_project = ? AND new_project = ?))) = ?"
    );
    // No component edge beyond the pair's own may lie outside the snapshot's edge list. The
    // pair's rows are left out (this statement deletes them, in either direction); the empty
    // list is `1=0`, so with no other edge in the snapshot none may exist here either.
    let listed = if edges.is_empty() {
        "1=0".to_string()
    } else {
        edges
            .iter()
            .map(|_| "(e.old_project = ? AND e.new_project = ?)")
            .collect::<Vec<_>>()
            .join(" OR ")
    };
    sql.push_str(&format!(
        " AND (SELECT COUNT(*) FROM project_aliases e WHERE e.old_project IN (SELECT p FROM proj) AND NOT ((e.old_project = ? AND e.new_project = ?) OR (e.old_project = ? AND e.new_project = ?)) AND NOT ({listed})) = 0"
    ));
    for table in [
        "project_memory",
        "project_questions",
        "project_reminders",
        "project_handoffs",
        "project_roles",
        "project_wake_checks",
        "project_memory_lifecycle",
    ] {
        sql.push_str(&format!(
            " AND (SELECT COUNT(*) FROM {table} WHERE project IN (SELECT p FROM proj)) = ?"
        ));
    }
    sql
}

pub fn alias_add(root: &Path, from: AliasFrom) -> Result<AliasOutcome, LedgerError> {
    alias_add_with(root, from, &Ledger::open()?)
}

pub fn alias_list(root: &Path) -> Result<AliasList, LedgerError> {
    alias_list_with(root, &Ledger::open()?)
}

pub fn alias_remove(root: &Path, from: AliasFrom) -> Result<AliasOutcome, LedgerError> {
    alias_remove_with(root, from, &Ledger::open()?)
}

/// #20 §1: no alias may touch the global namespace on either side, or the `COMPONENT` CTE
/// could reach `GLOBAL_PROJECT` from a project seed (or dissolve a project into it).
fn refuse_global_alias() -> LedgerError {
    LedgerError::Refused {
        code: "memory_alias_global",
        message: "the global-lessons namespace cannot be aliased; globals are read by scope (`--scope global`), not by project alias; nothing was written"
            .into(),
        detail: json!({"project": global_project()}),
    }
}

pub fn alias_add_with(
    root: &Path,
    from: AliasFrom,
    ledger: &Ledger,
) -> Result<AliasOutcome, LedgerError> {
    let current = project(root)?;
    let old = from.id();
    if old == global_project() || current == global_project() {
        return Err(refuse_global_alias());
    }
    if old == current {
        return Err("cannot alias a project to itself".into());
    }
    let snapshot = ledger.alias_snapshot(&old).map_err(not_recorded_read)?;
    if snapshot.ids.contains(&current) {
        return Ok(AliasOutcome {
            outcome: "already_linked",
            old_project: old,
            current_project: current,
            compatibility_note: None,
        });
    }
    // An old id holding only reminder, handoff, role, wake-check or lifecycle rows is accepted:
    // all are as real a reason to link a renamed project as memory or question rows.
    if snapshot.bodies.is_empty()
        && snapshot.questions.is_empty()
        && snapshot.reminders.is_empty()
        && snapshot.handoffs.is_empty()
        && snapshot.roles.is_empty()
        && snapshot.wake_checks.is_empty()
        && snapshot.lifecycle.is_empty()
    {
        return Err(ALIAS_EMPTY.into());
    }
    let args = vec![
        Cell::Text(old.clone()),
        Cell::Text(current.clone()),
        Cell::Text(notes_now()?),
        Cell::Text(usage::machine_id().into()),
        Cell::Text(old.clone()),
        Cell::Text(current.clone()),
        Cell::Text(current.clone()),
        Cell::Text(old.clone()),
    ];
    let inserted = ledger.alias_write(ALIAS_INSERT, &old, &current, args, 1)?;
    Ok(AliasOutcome {
        outcome: if inserted { "linked" } else { "already_linked" },
        old_project: old,
        current_project: current,
        compatibility_note: inserted.then_some(ALIAS_COMPATIBILITY),
    })
}

pub fn alias_list_with(root: &Path, ledger: &Ledger) -> Result<AliasList, LedgerError> {
    let snapshot = ledger.alias_snapshot(&project(root)?)?;
    let projects = snapshot
        .ids
        .into_iter()
        .map(|id| {
            let row_count = snapshot
                .bodies
                .iter()
                .filter(|(project, _)| project == &id)
                .count()
                + snapshot
                    .questions
                    .iter()
                    .filter(|(project, _)| project == &id)
                    .count();
            AliasProject {
                project_id: id,
                row_count,
            }
        })
        .collect();
    Ok(AliasList {
        aliases: snapshot.aliases,
        projects,
    })
}

/// The ids and histories removing the `old`–`current` edge would split apart: components
/// computed with the edge out, then every stored reference checked against the component of
/// the row that names it. `alias remove`'s refusal list; each retry runs it again over a
/// fresh snapshot (#33).
fn alias_crossing(
    snapshot: &AliasSnapshot,
    old: &str,
    current: &str,
) -> Result<BTreeSet<String>, LedgerError> {
    let mut components = BTreeMap::new();
    for id in &snapshot.ids {
        if components.contains_key(id) {
            continue;
        }
        let mut reached = BTreeSet::from([id.clone()]);
        loop {
            let before = reached.len();
            for other in &snapshot.aliases {
                if alias_is_edge(other, old, current) {
                    continue;
                }
                if reached.contains(&other.old_project) || reached.contains(&other.new_project) {
                    reached.insert(other.old_project.clone());
                    reached.insert(other.new_project.clone());
                }
            }
            if reached.len() == before {
                break;
            }
        }
        for member in reached {
            components.insert(member, id.clone());
        }
    }
    let mut locations: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (project, entry) in &snapshot.bodies {
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        locations.entry(&entry.id).or_default().insert(component);
    }
    let mut question_locations: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (project, event) in &snapshot.questions {
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        question_locations
            .entry(&event.id)
            .or_default()
            .insert(component);
    }
    let mut reminder_locations: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (project, event) in &snapshot.reminders {
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        reminder_locations
            .entry(&event.id)
            .or_default()
            .insert(component);
    }
    let mut crossing = BTreeSet::new();
    let mut check = |places: &BTreeMap<&str, BTreeSet<&str>>, id: &String, component: &String| {
        if !places
            .get(id.as_str())
            .is_some_and(|places| places.contains(component.as_str()))
        {
            crossing.insert(id.clone());
        }
    };
    for (project, entry) in &snapshot.bodies {
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        for id in entry.supersedes.iter().chain(entry.resolves.iter()) {
            check(&locations, id, component);
        }
    }
    // An answer or close names its ask in `question`, an answer the answers it replaces in
    // `replaces`, a duplicate close the kept question in `of`: each must stay in its component.
    for (project, event) in &snapshot.questions {
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        for id in event
            .question
            .iter()
            .chain(event.replaces.iter())
            .chain(event.of.iter())
        {
            check(&question_locations, id, component);
        }
    }
    // A defer or close names its add in `reminder`, a duplicate close the kept add in `of`
    // (exactly as a duplicate close names its question there): an id that exists somewhere
    // must stay in its component. An id no component holds at all is an orphan an older
    // cort already split off -- it blocks nothing.
    for (project, event) in &snapshot.reminders {
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        let close_of = (event.kind == EventKind::Close)
            .then(|| event.of.iter())
            .into_iter()
            .flatten();
        for id in event.reminder.iter().chain(close_of) {
            if reminder_locations
                .get(id.as_str())
                .is_some_and(|places| !places.contains(component.as_str()))
            {
                crossing.insert(id.clone());
            }
        }
    }
    // An adopt or drop names its item as `<event id>:<n>`, the event that wrote it: that event
    // must stay in the adopt's component, as a reminder's add must. A session's snaps and
    // sleeps are one history (its epochs, its last event, its handover), so they must all stay
    // in one component too. An item event no component holds is an orphan and blocks nothing.
    let mut handoff_locations: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut session_components: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (project, event) in &snapshot.handoffs {
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        handoff_locations
            .entry(&event.id)
            .or_default()
            .insert(component);
        if matches!(
            event.kind,
            crate::handoff::EventKind::Snap
                | crate::handoff::EventKind::Sleep
                | crate::handoff::EventKind::Seed
        ) {
            if let Some(session) = event.session.as_deref() {
                session_components
                    .entry(session)
                    .or_default()
                    .insert(component);
            }
        }
    }
    for (project, event) in &snapshot.handoffs {
        if !matches!(
            event.kind,
            crate::handoff::EventKind::Adopt | crate::handoff::EventKind::Drop
        ) {
            continue;
        }
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        if let Some(item) = event.item.as_deref() {
            let written_by = item.rsplit_once(':').map_or(item, |(event, _)| event);
            if handoff_locations
                .get(written_by)
                .is_some_and(|places| !places.contains(component.as_str()))
            {
                crossing.insert(item.to_string());
            }
        }
    }
    for (session, places) in &session_components {
        if places.len() > 1 {
            crossing.insert(format!("session {session}"));
        }
    }
    // A role's definitions, placements and leases fold as one state machine, and a session's
    // claim/renew/release events track one lease history: neither may be split across components.
    let mut role_components: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut role_session_components: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (project, event) in &snapshot.roles {
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        if let Some(role) = event.role.as_deref() {
            role_components.entry(role).or_default().insert(component);
        }
        if matches!(
            event.kind,
            crate::role::RoleEventKind::Claim
                | crate::role::RoleEventKind::Renew
                | crate::role::RoleEventKind::Release
        ) {
            if let Some(session) = event.session.as_deref() {
                role_session_components
                    .entry(session)
                    .or_default()
                    .insert(component);
            }
        }
    }
    for (role, places) in &role_components {
        if places.len() > 1 {
            crossing.insert(format!("role {role}"));
        }
    }
    for (session, places) in &role_session_components {
        if places.len() > 1 {
            crossing.insert(format!("role session {session}"));
        }
    }
    // A wake check's adds and removes fold by check name, so splitting one name breaks its state.
    let mut check_components: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (project, event) in &snapshot.wake_checks {
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        if let Some(check) = event.check.as_deref() {
            check_components.entry(check).or_default().insert(component);
        }
    }
    for (check, places) in &check_components {
        if places.len() > 1 {
            crossing.insert(format!("wake check {check}"));
        }
    }
    // A lifecycle event names the ledger entry it acts on in `entry`, the entry covering it in
    // `superseded_by`, and (2b §1) its declared parent in `parent`: an id that exists somewhere
    // must stay in its component, exactly as for a reminder. An id no component holds is an
    // orphan and blocks nothing.
    for (project, event) in &snapshot.lifecycle {
        let component = components
            .get(project)
            .ok_or_else(|| LedgerError::Message("invalid alias component".into()))?;
        for id in event
            .entry
            .iter()
            .chain(event.superseded_by.iter())
            .chain(event.parent.iter())
        {
            if locations
                .get(id.as_str())
                .is_some_and(|places| !places.contains(component.as_str()))
            {
                crossing.insert(id.clone());
            }
        }
    }
    Ok(crossing)
}

/// How many times `alias remove` may take a fresh snapshot after a concurrent write left the
/// edge untouched (#33): the first attempt plus two retries.
const ALIAS_REMOVE_ATTEMPTS: usize = 3;

pub fn alias_remove_with(
    root: &Path,
    from: AliasFrom,
    ledger: &Ledger,
) -> Result<AliasOutcome, LedgerError> {
    let current = project(root)?;
    let old = from.id();
    if old == global_project() || current == global_project() {
        return Err(refuse_global_alias());
    }
    for attempt in 0..ALIAS_REMOVE_ATTEMPTS {
        let snapshot = ledger.alias_snapshot(&current).map_err(not_recorded_read)?;
        let edge_count = snapshot
            .aliases
            .iter()
            .filter(|edge| alias_is_edge(edge, &old, &current))
            .count();
        if edge_count == 0 {
            if attempt == 0 {
                return Err(LedgerError::Message(
                    "alias is not linked directly to the current project".into(),
                ));
            }
            // The pair left between attempts: another machine removed it first.
            return Ok(AliasOutcome {
                outcome: "removed",
                old_project: old,
                current_project: current,
                compatibility_note: None,
            });
        }
        let crossing = alias_crossing(&snapshot, &old, &current)?;
        if !crossing.is_empty() {
            return Err(LedgerError::Message(format!(
                "alias_in_use: removing the alias would separate referenced ids: {}",
                crossing.into_iter().collect::<Vec<_>>().join(", ")
            )));
        }
        // The unlink is conditional (#33): the statement deletes nothing unless the component
        // is exactly what this snapshot saw -- every snapshot-read table holding, over the
        // component, the raw row count this snapshot saw, and no component alias edge beyond
        // the pair's own lying outside this snapshot's edge list. Equal counts behind different
        // edges could otherwise hide a write.
        let edges: Vec<(String, String)> = snapshot
            .aliases
            .iter()
            .filter(|edge| !alias_is_edge(edge, &old, &current))
            .map(|edge| (edge.old_project.clone(), edge.new_project.clone()))
            .collect();
        let mut args = vec![Cell::Text(current.clone())];
        args.extend(pair_args(&old, &current));
        args.extend(pair_args(&old, &current));
        args.push(Cell::Int(
            (snapshot.counts.aliases - edge_count as u64) as i64,
        ));
        // The edge-list clause's own pair exclusion, then the snapshot's edges, each bound.
        args.extend(pair_args(&old, &current));
        for (edge_old, edge_new) in &edges {
            args.push(Cell::Text(edge_old.clone()));
            args.push(Cell::Text(edge_new.clone()));
        }
        for count in [
            snapshot.counts.bodies,
            snapshot.counts.questions,
            snapshot.counts.reminders,
            snapshot.counts.handoffs,
            snapshot.counts.roles,
            snapshot.counts.wake_checks,
            snapshot.counts.lifecycle,
        ] {
            args.push(Cell::Int(count as i64));
        }
        match ledger.alias_remove_edge(&old, &current, &edges, args, edge_count as u64)? {
            AliasEdge::Gone => {
                return Ok(AliasOutcome {
                    outcome: "removed",
                    old_project: old,
                    current_project: current,
                    compatibility_note: None,
                });
            }
            // A concurrent write left the edge: take a fresh snapshot and run the whole
            // check again, so a write that now crosses the edge is refused as usual.
            AliasEdge::StillLinked => {}
        }
    }
    Err(LedgerError::Message(
        "alias_changed: the linked projects were written to while removing; nothing was removed, run it again".into(),
    ))
}

#[doc(hidden)]
pub fn status_with(
    root: &Path,
    ledger: &Ledger,
    database_url: &str,
) -> Result<MemoryStatus, LedgerError> {
    let project = project(root)?;
    let entries = ledger.read(&project)?;
    let project_ids = ledger.project_ids(&project)?;
    let globals = ledger.read(global_project())?;
    Ok(MemoryStatus {
        project_id: project,
        project_ids,
        project_id_source: project_source(),
        database_url: database_url.into(),
        remote: "ok",
        total_entries: entries.entries.len(),
        active_entries: memory::active_entries(&entries).len(),
        conflicts: conflicts(&entries),
        global_entries: memory::active_entries(&globals).len(),
    })
}

pub fn check(root: &Path) -> Result<Value, LedgerError> {
    let ledger = Ledger::open()?;
    let project = project(root)?;
    let entries = ledger.read(&project)?;
    Ok(
        json!({"remote":"ok","project_id":project,"total_entries":entries.entries.len(),
        "active_entries":memory::active_entries(&entries).len(),"conflicts":conflicts(&entries)}),
    )
}

pub fn resolve(
    root: &Path,
    key: &str,
    claim: &str,
    source: &Path,
    line: usize,
    supersedes: &[String],
) -> Result<MemoryEntry, LedgerError> {
    resolve_with(root, key, claim, source, line, supersedes, &Ledger::open()?)
}

pub fn resolve_with(
    root: &Path,
    key: &str,
    claim: &str,
    source: &Path,
    line: usize,
    supersedes: &[String],
    ledger: &Ledger,
) -> Result<MemoryEntry, LedgerError> {
    resolve_with_scope(
        root,
        key,
        claim,
        source,
        line,
        supersedes,
        ledger,
        RecordScope::Project,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_with_scope(
    root: &Path,
    key: &str,
    claim: &str,
    source: &Path,
    line: usize,
    supersedes: &[String],
    ledger: &Ledger,
    scope: RecordScope,
) -> Result<MemoryEntry, LedgerError> {
    if supersedes.len() < 2 {
        return Err("resolution needs at least two active ids".into());
    }
    let entry = make_entry(root, key, claim, Some((source, line)))?;
    let (target, caller) = scope.target(root)?;
    resolve_entry(entry, supersedes, ledger, &target, scope, &caller)
}

fn make_entry(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
) -> Result<MemoryEntry, LedgerError> {
    if let Some((source, line)) = source {
        let (source_root, source) = memory::record_source(root, source)?;
        let entry = memory::new_entry(&source_root, key, claim, &source, line, None)?;
        require_committed_source(&source_root, &source)?;
        Ok(entry)
    } else {
        Ok(memory::new_unsourced_entry(key, claim)?)
    }
}

pub fn resolve_optional(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
    supersedes: &[String],
) -> Result<MemoryEntry, LedgerError> {
    resolve_optional_scoped(root, key, claim, source, supersedes, RecordScope::Project)
}

pub fn resolve_optional_scoped(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
    supersedes: &[String],
    scope: RecordScope,
) -> Result<MemoryEntry, LedgerError> {
    if supersedes.len() < 2 {
        return Err("resolution needs at least two active ids".into());
    }
    let entry = make_entry(root, key, claim, source)?;
    let (target, caller) = scope.target(root)?;
    resolve_entry(entry, supersedes, &Ledger::open()?, &target, scope, &caller)
}

fn resolve_entry(
    mut entry: MemoryEntry,
    supersedes: &[String],
    ledger: &Ledger,
    target: &str,
    scope: RecordScope,
    caller: &str,
) -> Result<MemoryEntry, LedgerError> {
    if scope == RecordScope::Global {
        entry.origin_project = Some(caller.to_string());
    }
    let project = target;
    let before = ledger.read(project).map_err(not_recorded_read)?;
    let mut supersedes = resolve_ids(&before, supersedes)?;
    // The chain slot compares the stored JSON, so one set of ids must have one spelling.
    supersedes.sort();
    supersedes.dedup();
    entry.resolves = supersedes.clone();
    let active_ids: std::collections::HashSet<_> = memory::active_entries(&before)
        .into_iter()
        .filter(|item| item.key == entry.key)
        .map(|item| item.id.as_str())
        .collect();
    let requested: std::collections::HashSet<_> = supersedes.iter().map(String::as_str).collect();
    if active_ids.len() < 2 || requested.len() != supersedes.len() || requested != active_ids {
        return Err(LedgerError::Message("--supersedes must name every active id for this key exactly once; inspect memory status".into()));
    }
    let placeholders = vec!["?"; supersedes.len()].join(", ");
    let sql = format!("INSERT OR IGNORE INTO project_memory (project, id, body) SELECT ?, ?, ? WHERE (SELECT COUNT(DISTINCT id) FROM project_memory WHERE project IN ({COMPONENT}) AND id IN ({placeholders})) = {}", supersedes.len());
    let mut args = entry_args(project, &entry)?;
    args.push(Cell::Text(project.to_string()));
    args.extend(supersedes.iter().cloned().map(Cell::Text));
    let _ = ledger.db.execute(CREATE_CHAIN_INDEX, vec![]);
    ledger.write_checked(project, &entry, &sql, args, &supersedes, true)?;
    Ok(entry)
}

/// Why an id named no single ledger entry.
enum ResolveFailure {
    /// Not an exact id and not 8-64 lowercase hex characters.
    Malformed,
    Missing,
    Ambiguous(Vec<String>),
}

/// An exact id always names itself, whatever it looks like (imported ids need not be hex);
/// anything else is a unique lowercase-hex prefix of at least 8 characters, over all entries.
fn resolve_entry_id(before: &MemoryLedger, id: &str) -> Result<String, ResolveFailure> {
    if before.entries.iter().any(|entry| entry.id == id) {
        return Ok(id.to_string());
    }
    if !(8..=64).contains(&id.len())
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(ResolveFailure::Malformed);
    }
    let matches: BTreeSet<&str> = before
        .entries
        .iter()
        .filter(|entry| entry.id.starts_with(id))
        .map(|entry| entry.id.as_str())
        .collect();
    let mut found = matches.into_iter();
    match (found.next(), found.next()) {
        (None, _) => Err(ResolveFailure::Missing),
        (Some(only), None) => Ok(only.to_string()),
        (Some(first), Some(second)) => Err(ResolveFailure::Ambiguous(
            [first, second]
                .into_iter()
                .chain(found)
                .map(str::to_string)
                .collect(),
        )),
    }
}

/// `resolve_entry_id` for the lifecycle verbs: the failures carry the spec's codes.
pub(crate) fn resolve_one(before: &MemoryLedger, id: &str) -> Result<String, LedgerError> {
    resolve_entry_id(before, id).map_err(|failure| match failure {
        ResolveFailure::Malformed => LedgerError::Refused {
            code: "memory_id_unknown",
            message: format!(
                "{id:?} is not a ledger id; give a full id or at least 8 lowercase hex characters"
            ),
            detail: json!({"id": id}),
        },
        ResolveFailure::Missing => LedgerError::Refused {
            code: "memory_id_unknown",
            message: format!("no ledger entry has the id or id prefix {id}"),
            detail: json!({"id": id}),
        },
        ResolveFailure::Ambiguous(ids) => LedgerError::Refused {
            code: "memory_id_ambiguous",
            message: format!("{id} matches {}; give more characters", ids.join(", ")),
            detail: json!({"id": id, "matches": ids}),
        },
    })
}

fn resolve_ids(before: &MemoryLedger, ids: &[String]) -> Result<Vec<String>, LedgerError> {
    ids.iter()
        .map(|id| {
            resolve_entry_id(before, id).map_err(|failure| match failure {
                ResolveFailure::Malformed => LedgerError::Message(
                    "--supersedes requires a full id or at least 8 lowercase hex characters".into(),
                ),
                ResolveFailure::Missing => LedgerError::SupersedesMissing {
                    superseded: vec![id.clone()],
                },
                ResolveFailure::Ambiguous(matches) => LedgerError::Message(format!(
                    "ambiguous --supersedes {id}: {}",
                    matches.join(", ")
                )),
            })
        })
        .collect()
}

pub fn record(
    root: &Path,
    key: &str,
    claim: &str,
    source: &Path,
    line: usize,
    supersedes: Option<&str>,
) -> Result<MemoryEntry, LedgerError> {
    record_with(root, key, claim, source, line, supersedes, &Ledger::open()?)
}

pub fn record_with(
    root: &Path,
    key: &str,
    claim: &str,
    source: &Path,
    line: usize,
    supersedes: Option<&str>,
    ledger: &Ledger,
) -> Result<MemoryEntry, LedgerError> {
    let ids: Vec<String> = supersedes.into_iter().map(str::to_string).collect();
    record_options_with(root, key, claim, source, line, &ids, false, ledger)
}

pub fn record_options(
    root: &Path,
    key: &str,
    claim: &str,
    source: &Path,
    line: usize,
    supersedes: &[String],
    replace: bool,
) -> Result<MemoryEntry, LedgerError> {
    record_options_with(
        root,
        key,
        claim,
        source,
        line,
        supersedes,
        replace,
        &Ledger::open()?,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn record_options_with(
    root: &Path,
    key: &str,
    claim: &str,
    source: &Path,
    line: usize,
    supersedes: &[String],
    replace: bool,
    ledger: &Ledger,
) -> Result<MemoryEntry, LedgerError> {
    record_optional_with(
        root,
        key,
        claim,
        Some((source, line)),
        supersedes,
        replace,
        ledger,
    )
}

pub fn record_optional(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
    supersedes: &[String],
    replace: bool,
) -> Result<MemoryEntry, LedgerError> {
    record_optional_scoped(
        root,
        key,
        claim,
        source,
        supersedes,
        replace,
        RecordScope::Project,
        None,
    )
}

/// The `--waiting-until` shape check (#29), refused from the arguments alone.
pub fn check_waiting_until(waiting_until: Option<&str>) -> Result<(), LedgerError> {
    match waiting_until {
        Some(raw) if !crate::memory::valid_waiting_until(raw) => Err(LedgerError::Message(
            format!("memory_waiting_until_invalid: {raw} (accepted: YYYY-MM-DD)"),
        )),
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn record_optional_scoped(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
    supersedes: &[String],
    replace: bool,
    scope: RecordScope,
    waiting_until: Option<String>,
) -> Result<MemoryEntry, LedgerError> {
    record_optional_with_scope_waiting(
        root,
        key,
        claim,
        source,
        supersedes,
        replace,
        &Ledger::open()?,
        scope,
        waiting_until,
    )
}

pub fn record_optional_with(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
    supersedes: &[String],
    replace: bool,
    ledger: &Ledger,
) -> Result<MemoryEntry, LedgerError> {
    record_optional_with_scope(
        root,
        key,
        claim,
        source,
        supersedes,
        replace,
        ledger,
        RecordScope::Project,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn record_optional_with_scope(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
    supersedes: &[String],
    replace: bool,
    ledger: &Ledger,
    scope: RecordScope,
) -> Result<MemoryEntry, LedgerError> {
    record_optional_with_scope_waiting(
        root, key, claim, source, supersedes, replace, ledger, scope, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn record_optional_with_scope_waiting(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
    supersedes: &[String],
    replace: bool,
    ledger: &Ledger,
    scope: RecordScope,
    waiting_until: Option<String>,
) -> Result<MemoryEntry, LedgerError> {
    if replace && !supersedes.is_empty() {
        return Err("--replace conflicts with --supersedes".into());
    }
    check_waiting_until(waiting_until.as_deref())?;
    let mut entry = make_entry(root, key, claim, source)?;
    entry.waiting_until = waiting_until;
    let (target, caller) = scope.target(root)?;
    if scope == RecordScope::Global {
        entry.origin_project = Some(caller.clone());
    }
    if supersedes.len() >= 2 {
        return resolve_entry(entry, supersedes, ledger, &target, scope, &caller);
    }
    record_entry(
        entry,
        supersedes.first().map(String::as_str),
        replace,
        ledger,
        &target,
    )
}

/// What a `record --tag` wrote (2b §3.1, D3): the entry as landed, and the tag names whose
/// events landed with it, in flag order. `tags_set` is a name list here (the JSON field of
/// the same name, §3.3); the usage row carries only its count (§7).
#[derive(Debug)]
pub struct RecordedWithTags {
    pub entry: MemoryEntry,
    pub tags_set: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn record_tagged_optional_scoped(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
    supersedes: &[String],
    replace: bool,
    scope: RecordScope,
    tags: &[String],
    waiting_until: Option<String>,
) -> Result<RecordedWithTags, LedgerError> {
    record_tagged_optional_with_scope_waiting(
        root,
        key,
        claim,
        source,
        supersedes,
        replace,
        &Ledger::open()?,
        scope,
        tags,
        waiting_until,
    )
}

/// `record ... --tag <name>=<value>...` (2b §3.1, D3), **gated, entry first** (rev2 B1):
/// (1) every tag is validated and the bound namespace's lifecycle switch checked **before
/// any write** — a switch-off namespace refuses `memory_lifecycle_off` and stores no entry
/// either (a8/a21); (2) the entry insert runs exactly as a tagless record's (including the
/// multi-`--supersedes` resolution routing), so an ignored insert (`ChainTaken` /
/// `SupersedesMissing`) is the ordinary error and writes **zero** tag events — never an
/// orphan naming a missing entry; (3) only once that insert has landed does one checked
/// `tag` event per pair follow, in flag order, under the same target (the global namespace
/// for `--scope global`). A failure at (3) is the named partial commit
/// `memory_tag_not_recorded` (§3.1). `resolve` has no `--tag` (§3.1): tags for a resolving
/// entry are one `tag` verb after.
#[allow(clippy::too_many_arguments)]
pub fn record_tagged_optional_with_scope(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
    supersedes: &[String],
    replace: bool,
    ledger: &Ledger,
    scope: RecordScope,
    tags: &[String],
) -> Result<RecordedWithTags, LedgerError> {
    record_tagged_optional_with_scope_waiting(
        root, key, claim, source, supersedes, replace, ledger, scope, tags, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn record_tagged_optional_with_scope_waiting(
    root: &Path,
    key: &str,
    claim: &str,
    source: Option<(&Path, usize)>,
    supersedes: &[String],
    replace: bool,
    ledger: &Ledger,
    scope: RecordScope,
    tags: &[String],
    waiting_until: Option<String>,
) -> Result<RecordedWithTags, LedgerError> {
    check_waiting_until(waiting_until.as_deref())?;
    if replace && !supersedes.is_empty() {
        return Err("--replace conflicts with --supersedes".into());
    }
    // (1) Validate from the arguments alone — the `tag` verb's one validation
    // (`parse_tag_set`/`validate_tag_ops`: bounds, reserved names, duplicate names) —
    // then the switch, both before any write.
    let mut ops: Vec<crate::lifecycle_store::TagOp> = Vec::with_capacity(tags.len());
    for raw in tags {
        ops.push(crate::lifecycle_store::parse_tag_set(raw)?);
    }
    crate::lifecycle_store::validate_tag_ops(&ops)?;
    let (target, caller) = scope.target(root)?;
    crate::lifecycle_store::ensure_enabled(ledger, &target, scope == RecordScope::Global)?;
    let mut entry = make_entry(root, key, claim, source)?;
    entry.waiting_until = waiting_until;
    if scope == RecordScope::Global {
        entry.origin_project = Some(caller.clone());
    }
    // (2) The entry insert, exactly as today.
    let entry = if supersedes.len() >= 2 {
        resolve_entry(entry, supersedes, ledger, &target, scope, &caller)?
    } else {
        record_entry(
            entry,
            supersedes.first().map(String::as_str),
            replace,
            ledger,
            &target,
        )?
    };
    // (3) Tags only after the insert landed. `RecordScope` binds only the caller's
    // project or the global namespace, so the completing command's binding is the
    // lifecycle `Scope` with `global` set exactly for a global record.
    crate::lifecycle_store::write_record_tags(
        ledger,
        &target,
        &crate::lifecycle_store::Scope {
            project: None,
            global: scope == RecordScope::Global,
        },
        &entry.id,
        &ops,
    )?;
    Ok(RecordedWithTags {
        tags_set: ops.iter().map(|op| op.name.clone()).collect(),
        entry,
    })
}

/// The result memory `remind close --reason done --memory <key>` writes (#29): an
/// unsourced entry under the same key (supersession requires the same key) whose
/// claim is the close note verbatim, superseding `supersedes` — the sole active
/// entry for that key, checked by the caller. `record_entry`'s own refusals and
/// `OutcomeUnknown` propagate unchanged.
pub fn record_result_with(
    root: &Path,
    key: &str,
    claim: &str,
    supersedes: &str,
    ledger: &Ledger,
) -> Result<MemoryEntry, LedgerError> {
    let entry = make_entry(root, key, claim, None)?;
    let (target, _) = RecordScope::Project.target(root)?;
    record_entry(entry, Some(supersedes), false, ledger, &target)
}

fn record_entry(
    mut entry: MemoryEntry,
    supersedes: Option<&str>,
    replace: bool,
    ledger: &Ledger,
    target: &str,
) -> Result<MemoryEntry, LedgerError> {
    let project = target;
    let before = ledger.read(project).map_err(not_recorded_read)?;
    let active = memory::active_entries(&before);
    let same_key: Vec<_> = active.iter().filter(|e| e.key == entry.key).collect();
    if replace && same_key.is_empty() {
        return Err("no active entry has this key; drop --replace".into());
    }
    if replace && same_key.len() > 1 {
        return Err(LedgerError::Message(format!(
            "conflicting active entries: {}; repeat --supersedes for every active id",
            same_key
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let resolved = if replace {
        Some(same_key[0].id.clone())
    } else if let Some(id) = supersedes {
        Some(resolve_ids(&before, &[id.to_string()])?.remove(0))
    } else {
        None
    };
    if same_key.len() > 1 {
        return Err(LedgerError::Message(
            "conflicting active entries for this key".into(),
        ));
    }
    let supersedes = resolved.as_deref();
    match supersedes {
        Some(id) if !active.iter().any(|e| e.id == id && e.key == entry.key) => {
            return Err(LedgerError::Message(
                "superseded id must be the active entry for the same key".into(),
            ))
        }
        None if !same_key.is_empty() => {
            return Err(LedgerError::Message(format!(
                "an active entry has this key: {}; pass --supersedes or --replace",
                same_key[0].id
            )))
        }
        _ => {}
    }
    entry.supersedes = resolved;
    let supersedes = entry.supersedes.as_deref();
    let mut args = entry_args(project, &entry)?;
    let (sql, old) = match supersedes {
        Some(id) => {
            args.push(Cell::Text(project.to_string()));
            args.push(Cell::Text(id.into()));
            (format!("INSERT OR IGNORE INTO project_memory (project, id, body) SELECT ?, ?, ? WHERE (SELECT COUNT(DISTINCT id) FROM project_memory WHERE project IN ({COMPONENT}) AND id = ?) = 1"), vec![id.to_string()])
        }
        None => (
            "INSERT OR IGNORE INTO project_memory (project, id, body) VALUES (?, ?, ?)".to_string(),
            Vec::new(),
        ),
    };
    let _ = ledger.db.execute(CREATE_CHAIN_INDEX, vec![]);
    ledger.write_checked(project, &entry, &sql, args, &old, false)?;
    Ok(entry)
}

/// What `globalize` wrote: the new global entry and the origin it was lifted from (#20 §3).
#[derive(Debug)]
pub struct Globalized {
    pub entry: MemoryEntry,
    pub origin_project: String,
    pub origin_id: String,
    pub origin_key: String,
}

impl Globalized {
    /// The verb's JSON answer (§3): `globalized`, the global entry view, and the origin.
    pub fn to_json(&self) -> Value {
        json!({
            "outcome": "globalized",
            "entry": memory::entry_view(&self.entry),
            "origin": {
                "project": self.origin_project,
                "id": self.origin_id,
                "key": self.origin_key,
            },
        })
    }
}

/// `-f lean` for `record` and `resolve`, one line: `recorded <id8> <key>`, then
/// ` (supersedes <id8>,...)` when it replaced something.
pub fn render_record_lean(verb: &str, payload: &Value) -> String {
    use crate::memory_tiers::lean_field;
    let id8 = |id: &str| lean_field(&id.chars().take(8).collect::<String>());
    let text = |name: &str| payload[name].as_str().unwrap_or("");
    // A resolution of a conflict lists every id under `resolves`; a replacement names one.
    let replaced: Vec<String> = match payload["resolves"].as_array() {
        Some(ids) if !ids.is_empty() => ids.iter().filter_map(Value::as_str).map(id8).collect(),
        _ => payload["supersedes"]
            .as_str()
            .map(id8)
            .into_iter()
            .collect(),
    };
    let mut line = format!("{verb} {} {}", id8(text("id")), lean_field(text("key")));
    if !replaced.is_empty() {
        line.push_str(&format!(" (supersedes {})", replaced.join(",")));
    }
    line.push('\n');
    line
}

/// `--lean` for `globalize`, one line (§3): `globalized <new-id8> from <origin-id8>`.
pub fn render_globalize_lean(payload: &Value) -> String {
    let id8 = |value: &Value| -> String {
        let id = value.as_str().unwrap_or_default();
        let short: String = id.chars().take(8).collect();
        if short.is_empty() {
            "-".to_string()
        } else {
            short
        }
    };
    format!(
        "globalized {} from {}\n",
        id8(&payload["entry"]["id"]),
        id8(&payload["origin"]["id"])
    )
}

fn globalize_refuse(code: &'static str, message: String, detail: Value) -> LedgerError {
    LedgerError::Refused {
        code,
        message,
        detail,
    }
}

/// Follow `supersedes`/`resolves` from `id` to the entry that is active now (the lifecycle
/// verbs' `active_successor` rule, kept here so `globalize` names the same successor).
fn active_successor_id(data: &MemoryLedger, id: &str) -> Option<String> {
    let active = memory::active_entries(data);
    let mut current = id.to_string();
    for _ in 0..=data.entries.len() {
        let next = data.entries.iter().find(|entry| {
            entry.supersedes.as_deref() == Some(current.as_str())
                || entry.resolves.contains(&current)
        })?;
        if active.iter().any(|entry| entry.id == next.id) {
            return Some(next.id.clone());
        }
        current = next.id.clone();
    }
    None
}

pub fn globalize(
    root: &Path,
    id: &str,
    claim_override: Option<&str>,
) -> Result<Globalized, LedgerError> {
    globalize_with(root, &Ledger::open()?, id, claim_override)
}

/// Lift an active project entry to a new global entry (#20 §3): a copy under
/// `GLOBAL_PROJECT` with the same key and verbatim source fields, the origin entry untouched.
/// Without `claim_override` the claim is copied verbatim; with it, the global copy carries
/// the reshaped text and the origin keeps its own. Every refusal is decided before any write
/// and names its next step.
pub fn globalize_with(
    root: &Path,
    ledger: &Ledger,
    id: &str,
    claim_override: Option<&str>,
) -> Result<Globalized, LedgerError> {
    // A blank override is refused from the arguments alone (`new_entry`'s claim rule).
    let claim_override = match claim_override {
        Some(text) if text.trim().is_empty() => {
            return Err(LedgerError::Message("claim must be nonempty".into()));
        }
        Some(text) => Some(text.trim()),
        None => None,
    };
    let caller = project(root)?;
    let (data, rows, row_projects) = ledger
        .read_projected_with_lifecycle(&caller)
        .map_err(not_recorded_read)?;
    let global = global_project();
    let full = match resolve_entry_id(&data, id) {
        Ok(full) => full,
        Err(ResolveFailure::Missing) => {
            // Not in the caller's component: it may already be a global entry (§3). An id
            // absent from both scopes keeps today's resolution refusal, unchanged.
            let globals = ledger.read(global).map_err(not_recorded_read)?;
            if let Ok(found) = resolve_entry_id(&globals, id) {
                let key = globals
                    .entries
                    .iter()
                    .find(|entry| entry.id == found)
                    .map(|entry| entry.key.clone())
                    .unwrap_or_default();
                return Err(globalize_refuse(
                    "memory_already_global",
                    format!(
                        "{found} is already a global entry; nothing was written; correct it with `cort memory record --scope global --supersedes {found} …`"
                    ),
                    json!({"id": found, "key": key}),
                ));
            }
            return Err(resolve_one(&data, id).unwrap_err());
        }
        Err(_) => return Err(resolve_one(&data, id).unwrap_err()),
    };
    let origin = data
        .entries
        .iter()
        .find(|entry| entry.id == full)
        .ok_or_else(|| LedgerError::Message("invalid remote memory row".into()))?
        .clone();
    if !memory::active_entries(&data)
        .iter()
        .any(|entry| entry.id == full)
    {
        let successor = active_successor_id(&data, &full);
        let named = successor
            .as_deref()
            .unwrap_or("an entry the ledger no longer lists");
        return Err(globalize_refuse(
            "memory_entry_superseded",
            format!(
                "{full} was superseded by {named}; globalize {named} instead; nothing was written"
            ),
            json!({"id": full, "successor": successor}),
        ));
    }
    let origin_project = row_projects.get(&full).cloned().ok_or_else(|| {
        LedgerError::Message(format!("memory {full} has no stored project in the read"))
    })?;
    if origin_project == global {
        return Err(globalize_refuse(
            "memory_already_global",
            format!(
                "{full} is already a global entry; nothing was written; correct it with `cort memory record --scope global --supersedes {full} …`"
            ),
            json!({"id": full, "key": origin.key}),
        ));
    }
    // A hidden lesson (archived/dropped/wrong on an enabled project) is not silently
    // resurrected fleet-wide; an off project's view names no hidden state, as everywhere.
    let now = crate::remind_store::now_ns()?;
    let view = crate::memory_lifecycle::fold(&data, rows.events, rows.unreadable, now, None);
    if let Some(state) = view.state_of(&full).filter(|state| state.is_hidden()) {
        return Err(globalize_refuse(
            "memory_entry_hidden",
            format!(
                "{full} is hidden (state={}); restore it first, or record fresh at global scope with `cort memory record --scope global …`; nothing was written",
                state.as_str()
            ),
            json!({"id": full, "key": origin.key, "state": state.as_str()}),
        ));
    }
    // `globalize` never supersedes on the author's behalf (§3): an active global under the
    // same key refuses, naming the global id and the correcting command.
    let globals = ledger.read(global).map_err(not_recorded_read)?;
    let active_global: Vec<&MemoryEntry> = memory::active_entries(&globals)
        .into_iter()
        .filter(|entry| entry.key == origin.key)
        .collect();
    if let Some(existing) = active_global.first() {
        let active_ids: Vec<&str> = active_global
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        return Err(globalize_refuse(
            "memory_key_taken",
            format!(
                "key {:?} already has an active global entry {}; nothing was written; correct it with `cort memory record --scope global --supersedes {} …`",
                origin.key, existing.id, existing.id
            ),
            json!({"key": origin.key, "existing_id": existing.id, "active_ids": active_ids, "origin_id": full}),
        ));
    }
    let mut entry = origin.clone();
    if let Some(text) = claim_override {
        entry.claim = text.to_string();
    }
    // A new id is minted (§3): reusing the origin id under `GLOBAL_PROJECT` would make
    // bare-id lookup across scopes ambiguous forever; `origin_entry` carries the trace.
    // Source fields are carried verbatim and never revalidated against the caller's cwd.
    entry.id = digest(&format!(
        "{}\0{}\0{}\0{}\0{}",
        entry.key, entry.claim, origin_project, full, now
    ));
    entry.supersedes = None;
    entry.resolves = Vec::new();
    entry.recorded_at = now.to_string();
    entry.recorded_machine = Some(usage::machine_id().to_string());
    entry.recorded_machine_source = Some(usage::machine_id_source().to_string());
    entry.origin_project = Some(origin_project.clone());
    entry.origin_entry = Some(full.clone());
    let _ = ledger.db.execute(CREATE_CHAIN_INDEX, vec![]);
    ledger.write_checked(
        global,
        &entry,
        "INSERT OR IGNORE INTO project_memory (project, id, body) VALUES (?, ?, ?)",
        entry_args(global, &entry)?,
        &[],
        false,
    )?;
    Ok(Globalized {
        entry,
        origin_project,
        origin_id: full,
        origin_key: origin.key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Visibility degrade (2026-12-16) at the global ≤5 cap: fresh hits fill the cap
    /// before long-quiet-expired ones however the stale hits score; the kept stale hits
    /// follow them in score order, all labelled global, and the omitted count is exact.
    #[test]
    fn cap_global_hits_keeps_fresh_above_stale() {
        fn entry(id: &str, key: &str, recorded_at: &str) -> MemoryEntry {
            serde_json::from_value(json!({
                "id": id, "key": key, "claim": "c", "recorded_at": recorded_at,
                "source": "unused", "source_line": 1, "source_sha256": "", "unsourced": true
            }))
            .unwrap()
        }
        fn hit(id: &str, key: &str, recorded_at: &str, stale: bool) -> memory::MemoryHit {
            memory::MemoryHit {
                entry: entry(id, key, recorded_at),
                matched_terms: None,
                evidence_status: "unsourced".into(),
                source_file_changed: None,
                source_line_status: None,
                source_line_now: None,
                lifecycle: None,
                scope: None,
                origin_project: None,
                tags: None,
                parent: None,
                children: None,
                path: None,
                waiting_until: None,
                stale,
            }
        }
        let mut hits: Vec<memory::MemoryHit> = vec![
            hit("fresh1", "aaa-fresh1", "20", false),
            hit("fresh2", "aaa-fresh2", "19", false),
        ];
        for n in 1..=5 {
            hits.push(hit(
                &format!("stale{n}"),
                &format!("zzz-stale{n}"),
                &format!("{}", 30 - n),
                true,
            ));
        }
        let scores: HashMap<String, f64> = (1..=5)
            .map(|n| (format!("stale{n}"), (10 - n) as f64))
            .collect();
        let mut recall = MemoryRecall {
            ledger_status: "present".into(),
            sync_status: None,
            match_kind: None,
            hits,
            lifecycle_unreadable: None,
            lifecycle_hint: None,
            global_match_kind: None,
            global_omitted: None,
        };
        let omitted = cap_global_hits(&mut recall, Some(&scores));
        assert_eq!(omitted, 2);
        let ids: Vec<&str> = recall.hits.iter().map(|h| h.entry.id.as_str()).collect();
        // Fresh first (key order at equal zero score), then stale by score desc; the
        // two lowest-scoring stale hits are the ones the cap leaves out.
        assert_eq!(ids, ["fresh1", "fresh2", "stale1", "stale2", "stale3"]);
        assert!(recall
            .hits
            .iter()
            .all(|h| h.scope.as_deref() == Some("global")));
        assert!(recall.hits[2].stale && !recall.hits[0].stale);
    }

    #[cfg(unix)]
    #[test]
    fn origin_classification_requires_matching_exit_code_and_stderr() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::{ExitStatus, Output};

        for (code, stderr, no_project) in [
            (
                128,
                "fatal: not a git repository (or any of the parent directories): .git",
                true,
            ),
            (2, "error: No such remote 'origin'", true),
            (2, "fatal: not a git repository", false),
            (128, "error: No such remote 'origin'", false),
            (
                128,
                "fatal: detected dubious ownership in repository",
                false,
            ),
            (
                128,
                "fatal: unable to read config file: Permission denied",
                false,
            ),
            (1, "", false),
        ] {
            let result = origin_from_output(Output {
                status: ExitStatus::from_raw(code << 8),
                stdout: vec![],
                stderr: stderr.as_bytes().to_vec(),
            });
            if no_project {
                assert_eq!(result, Err(OriginError::NoProject), "{code}: {stderr}");
            } else {
                assert_eq!(
                    result,
                    Err(OriginError::Failed(
                        "project needs an origin remote or CORT_MEMORY_PROJECT".into()
                    )),
                    "{code}: {stderr}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn origin_output_rejects_empty_and_non_utf8_remotes() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::{ExitStatus, Output};

        for stdout in [b" \n".to_vec(), vec![0xff]] {
            let result = origin_from_output(Output {
                status: ExitStatus::from_raw(0),
                stdout,
                stderr: vec![],
            });
            assert!(matches!(result, Err(OriginError::Failed(_))));
        }
        assert_eq!(
            origin_from_output(Output {
                status: ExitStatus::from_raw(0),
                stdout: b"https://example.test/team/project.git\n".to_vec(),
                stderr: vec![],
            }),
            Ok(digest("example.test/team/project"))
        );
    }

    #[test]
    fn origin_spawn_error_keeps_its_public_message() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing");
        assert!(matches!(
            resolve_git_origin(&missing),
            Err(OriginError::Failed(_))
        ));
        assert!(project_from_git_origin(&missing)
            .unwrap_err()
            .starts_with("cannot identify project Git remote: "));
    }

    #[test]
    fn chain_slots_reject_second_root_and_second_successor() {
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(crate::remote::SqliteTransport::new().unwrap()),
        )
        .unwrap();
        ledger.read("p").unwrap();
        ledger.db.execute(CREATE_CHAIN_INDEX, vec![]).unwrap();
        let mut entry: MemoryEntry = serde_json::from_value(json!({"id":"root","key":"choice","claim":"A","source":"decision.md","source_line":1,"source_sha256":"hash","recorded_at":"1"})).unwrap();
        let sql = "INSERT OR IGNORE INTO project_memory (project, id, body) VALUES (?, ?, ?)";
        ledger
            .write_checked(
                "p",
                &entry,
                sql,
                entry_args("p", &entry).unwrap(),
                &[],
                false,
            )
            .unwrap();
        entry.id = "other-root".into();
        assert_eq!(
            ledger.write_checked(
                "p",
                &entry,
                sql,
                entry_args("p", &entry).unwrap(),
                &[],
                false
            ),
            Err(LedgerError::ChainTaken {
                key: "choice".into(),
                existing_id: "root".into(),
                resolution: false,
            })
        );
        entry.id = "successor".into();
        entry.supersedes = Some("root".into());
        ledger
            .write_checked(
                "p",
                &entry,
                sql,
                entry_args("p", &entry).unwrap(),
                &["root".into()],
                false,
            )
            .unwrap();
        entry.id = "other-successor".into();
        assert_eq!(
            ledger.write_checked(
                "p",
                &entry,
                sql,
                entry_args("p", &entry).unwrap(),
                &["root".into()],
                false
            ),
            Err(LedgerError::ChainTaken {
                key: "choice".into(),
                existing_id: "successor".into(),
                resolution: false,
            })
        );
        assert_eq!(ledger.read("p").unwrap().entries.len(), 2);
    }

    #[test]
    fn chain_slots_reject_reversed_resolution_ids() {
        use std::cell::RefCell;
        use std::rc::Rc;

        // Replay the losing writer's preflight read from before the winner committed.
        #[derive(Default)]
        struct ReadSnapshot {
            body: Option<Vec<u8>>,
            replay: bool,
        }
        struct SnapshotTransport {
            inner: crate::remote::SqliteTransport,
            snapshot: Rc<RefCell<ReadSnapshot>>,
        }
        impl Transport for SnapshotTransport {
            fn post(
                &self,
                url: &str,
                body: &[u8],
                headers: &[(&str, &str)],
            ) -> Result<Vec<u8>, crate::remote::RemoteError> {
                let read = String::from_utf8_lossy(body)
                    .contains("SELECT project, body FROM project_memory");
                if read && self.snapshot.borrow().replay {
                    self.snapshot.borrow_mut().replay = false;
                    return Ok(self.snapshot.borrow().body.clone().unwrap());
                }
                let response = self.inner.post(url, body, headers)?;
                if read && self.snapshot.borrow().body.is_none() {
                    self.snapshot.borrow_mut().body = Some(response.clone());
                }
                Ok(response)
            }
        }
        let root = tempfile::tempdir().unwrap();
        for args in [
            vec!["init"],
            vec![
                "remote",
                "add",
                "origin",
                "https://example.test/resolution.git",
            ],
        ] {
            assert!(Command::new("git")
                .args(args)
                .current_dir(root.path())
                .output()
                .unwrap()
                .status
                .success());
        }
        let snapshot = Rc::new(RefCell::new(ReadSnapshot::default()));
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(SnapshotTransport {
                inner: crate::remote::SqliteTransport::new().unwrap(),
                snapshot: snapshot.clone(),
            }),
        )
        .unwrap();
        let project = project(root.path()).unwrap();
        ledger.read(&project).unwrap();
        ledger.db.execute(CREATE_CHAIN_INDEX, vec![]).unwrap();
        // Conflicting roots in aliased projects still allow the unique index to exist.
        ledger
            .db
            .execute(
                "INSERT INTO project_aliases VALUES (?, 'other', 'now', 'test')",
                vec![Cell::Text(project.clone())],
            )
            .unwrap();
        let first = memory::new_unsourced_entry("choice", "A").unwrap();
        let second = memory::new_unsourced_entry("choice", "B").unwrap();
        for (project, entry) in [(project.as_str(), &first), ("other", &second)] {
            ledger
                .db
                .execute(
                    "INSERT INTO project_memory VALUES (?, ?, ?)",
                    entry_args(project, entry).unwrap(),
                )
                .unwrap();
        }
        snapshot.borrow_mut().body = None;
        let mut ids = vec![first.id, second.id];
        ids.sort();
        ids.reverse(); // The first writer must canonicalize an unsorted input too.
        let winner = resolve_entry(
            memory::new_unsourced_entry("choice", "winner").unwrap(),
            &ids,
            &ledger,
            &project,
            RecordScope::Project,
            &project,
        )
        .unwrap();
        ids.reverse();
        assert_eq!(winner.resolves, ids);
        snapshot.borrow_mut().replay = true;
        assert_eq!(
            resolve_entry(
                memory::new_unsourced_entry("choice", "loser").unwrap(),
                &ids,
                &ledger,
                &project,
                RecordScope::Project,
                &project,
            )
            .unwrap_err(),
            LedgerError::ChainTaken {
                key: "choice".into(),
                existing_id: winner.id.clone(),
                resolution: true,
            }
        );
        let after = ledger.read(&project).unwrap();
        assert_eq!(after.entries.len(), 3);
        assert_eq!(memory::active_entries(&after)[0].id, winner.id);
    }

    #[test]
    fn project_id_matches_common_git_remote_spellings() {
        let expected = normalize_remote("https://github.com/yanggf8/claudecat.git");
        assert_eq!(
            normalize_remote("git@github.com:yanggf8/claudecat.git"),
            expected
        );
        assert_eq!(
            normalize_remote("ssh://git@github.com/yanggf8/claudecat"),
            expected
        );
    }

    #[test]
    fn remote_rows_isolate_projects_and_preserve_supersession() {
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(crate::remote::SqliteTransport::new().unwrap()),
        )
        .unwrap();
        let insert = |project: &str, entry: &MemoryEntry| -> Result<(), String> {
            let body = serde_json::to_string(entry).map_err(|e| e.to_string())?;
            ledger
                .db
                .execute(
                    "INSERT OR IGNORE INTO project_memory (project, id, body) VALUES (?, ?, ?)",
                    entry_args(project, entry).map_err(|e| format!("{e:?}"))?,
                )
                .map_err(|e| e.kind.as_str().to_string())?;
            let rows = ledger.read_bodies(project).map_err(|e| format!("{e:?}"))?;
            let stored = rows
                .into_iter()
                .find(|row| {
                    serde_json::from_str::<MemoryEntry>(row).is_ok_and(|e| e.id == entry.id)
                })
                .ok_or("memory id conflict without an existing row")?;
            if !same_claim(&stored, &body) {
                return Err("memory id collision with different content".into());
            }
            Ok(())
        };
        ledger.read("project-a").unwrap();
        let first = MemoryEntry {
            id: "first".into(),
            key: "choice".into(),
            claim: "A".into(),
            source: "decision.md".into(),
            source_line: 1,
            source_sha256: "hash".into(),
            unsourced: false,
            source_line_sha256: None,
            recorded_at: "1".into(),
            supersedes: None,
            resolves: Vec::new(),
            recorded_machine: None,
            recorded_machine_source: None,
            origin_project: None,
            origin_entry: None,
            waiting_until: None,
        };
        let mut second = first.clone();
        second.id = "second".into();
        second.claim = "B".into();
        second.recorded_at = "0".into(); // a different machine may have a slow clock
        second.supersedes = Some("first".into());
        insert("project-a", &first).unwrap();
        insert("project-a", &first).unwrap();
        let mut collision = first.clone();
        collision.claim = "tampered".into();
        assert!(insert("project-a", &collision).is_err());
        // An older client re-serializes a row without the stamp: same claim, same id, both
        // directions.
        let mut stamped = first.clone();
        stamped.recorded_machine = Some("machine-a".into());
        stamped.recorded_machine_source = Some("etc-machine-id".into());
        insert("project-a", &stamped).unwrap();
        stamped.id = "stamped".into();
        insert("project-c", &stamped).unwrap();
        let mut unstamped = stamped.clone();
        unstamped.recorded_machine = None;
        unstamped.recorded_machine_source = None;
        insert("project-c", &unstamped).unwrap();
        // Two present stamps that disagree are two writers claiming one id: a replay or a
        // collision, never an older client. Same claim or not, it is refused.
        let mut restamped = stamped.clone();
        restamped.recorded_machine = Some("machine-b".into());
        assert!(insert("project-c", &restamped).is_err());
        restamped.claim = "tampered".into();
        assert!(insert("project-c", &restamped).is_err());
        insert("project-a", &second).unwrap();
        insert("project-b", &first).unwrap();
        let a = ledger.read("project-a").unwrap();
        let b = ledger.read("project-b").unwrap();
        assert_eq!(a.entries.len(), 2);
        assert_eq!(memory::active_entries(&a)[0].claim, "B");
        assert_eq!(b.entries.len(), 1);
        assert_eq!(b.entries[0].claim, "A");
    }

    /// A transport that keeps every request body and answers through a real SQLite.
    struct Recording {
        inner: std::sync::Arc<crate::remote::SqliteTransport>,
        bodies: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Transport for Recording {
        fn post(
            &self,
            url: &str,
            body: &[u8],
            headers: &[(&str, &str)],
        ) -> Result<Vec<u8>, crate::remote::RemoteError> {
            self.bodies
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(body).into_owned());
            self.inner.post(url, body, headers)
        }
    }

    fn recording_db() -> (
        RemoteDb,
        std::sync::Arc<crate::remote::SqliteTransport>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let inner = std::sync::Arc::new(crate::remote::SqliteTransport::new().unwrap());
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let db = RemoteDb::new(
            "https://example.test",
            "test",
            Box::new(Recording {
                inner: inner.clone(),
                bodies: bodies.clone(),
            }),
        )
        .unwrap();
        (db, inner, bodies)
    }

    fn sql_error(kind: ErrorKind, message: &str) -> RemoteError {
        let body = json!({"results":[{"type":"error","error":{"code":"SQLITE_ERROR","message":message}},{"type":"ok"}]});
        struct Canned(Vec<u8>);
        impl Transport for Canned {
            fn post(&self, _: &str, _: &[u8], _: &[(&str, &str)]) -> Result<Vec<u8>, RemoteError> {
                Ok(self.0.clone())
            }
        }
        let db = RemoteDb::new(
            "https://example.test",
            "test",
            Box::new(Canned(body.to_string().into_bytes())),
        )
        .unwrap();
        let mut error = db.execute("SELECT 1", vec![]).unwrap_err();
        error.kind = kind;
        error
    }

    #[test]
    fn missing_table_reads_both_servers_phrasing() {
        assert!(missing_table(&sql_error(
            ErrorKind::Sql,
            "no such table: project_memory"
        )));
        assert!(missing_table(&sql_error(
            ErrorKind::Sql,
            "Parse error: no such table: project_aliases"
        )));
        assert!(!missing_table(&sql_error(
            ErrorKind::Sql,
            "no such column: body"
        )));
        assert!(!missing_table(&sql_error(
            ErrorKind::Busy,
            "no such table: project_memory"
        )));
    }

    #[test]
    fn pipeline_provisioned_creates_tables_only_after_a_miss() {
        let (db, _inner, bodies) = recording_db();
        let stmts = [Stmt::new("SELECT body FROM project_memory", vec![])];
        let results = pipeline_provisioned(&db, &stmts).unwrap();
        assert!(results[0].rows.is_empty());
        {
            let sent = bodies.lock().unwrap();
            // The read, the schema pipeline, the read again: nothing more.
            assert_eq!(sent.len(), 3, "{sent:?}");
            assert!(!sent[0].contains("CREATE"));
            assert!(sent[1].contains("CREATE TABLE IF NOT EXISTS project_memory_lifecycle"));
            assert!(!sent[2].contains("CREATE"));
        }
        bodies.lock().unwrap().clear();
        pipeline_provisioned(&db, &stmts).unwrap();
        let sent = bodies.lock().unwrap();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(!sent[0].contains("CREATE"));
    }

    #[test]
    fn pipeline_provisioned_sends_the_statements_once_more_at_most() {
        let (db, _inner, bodies) = recording_db();
        // A table no schema statement creates: the second send fails too and is returned.
        let stmts = [Stmt::new("SELECT body FROM not_in_schema", vec![])];
        let error = pipeline_provisioned(&db, &stmts).unwrap_err();
        assert!(missing_table(&error));
        assert_eq!(bodies.lock().unwrap().len(), 3);
    }

    /// Forwards to SQLite but fails the `n`th post as a refused connection (`never_sent`).
    struct RefuseNth {
        inner: crate::remote::SqliteTransport,
        n: usize,
        posts: std::sync::atomic::AtomicUsize,
    }
    impl Transport for std::sync::Arc<RefuseNth> {
        fn post(
            &self,
            url: &str,
            body: &[u8],
            headers: &[(&str, &str)],
        ) -> Result<Vec<u8>, RemoteError> {
            let post = self.posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if post == self.n {
                return Err(RemoteError::new(ErrorKind::Unreachable, "refused").unsent());
            }
            self.inner.post(url, body, headers)
        }
    }
    fn refusing(n: usize) -> (RemoteDb, std::sync::Arc<RefuseNth>) {
        let transport = std::sync::Arc::new(RefuseNth {
            inner: crate::remote::SqliteTransport::new().unwrap(),
            n,
            posts: std::sync::atomic::AtomicUsize::new(0),
        });
        let db =
            RemoteDb::new("https://example.test", "test", Box::new(transport.clone())).unwrap();
        (db, transport)
    }
    const REMINDER_INSERT: &str =
        "INSERT INTO project_reminders (project, id, body) VALUES (?, ?, ?)";
    fn reminder_args() -> Vec<Cell> {
        vec![
            Cell::Text("p".into()),
            Cell::Text("e1".into()),
            Cell::Text("{}".into()),
        ]
    }

    #[test]
    fn a_first_send_that_never_left_stays_never_sent_and_provisions_nothing() {
        let (db, transport) = refusing(1);
        let error = execute_provisioned(&db, REMINDER_INSERT, reminder_args()).unwrap_err();
        assert!(error.never_sent());
        assert_eq!(transport.posts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_resend_after_provisioning_that_never_left_may_still_have_been_sent() {
        // Post 1 reached the server (it answered: no such table), post 2 created the tables, and
        // post 3, the insert's second attempt, was refused at connect: the first attempt of the
        // same insert was sent, so the final error must not claim "never sent".
        let (db, transport) = refusing(3);
        let error = execute_provisioned(&db, REMINDER_INSERT, reminder_args()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unreachable);
        assert!(!error.never_sent());
        assert_eq!(transport.posts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn a_provisioning_pipeline_that_never_left_after_a_sent_insert_may_still_have_been_sent() {
        let (db, _transport) = refusing(2);
        let error = execute_provisioned(&db, REMINDER_INSERT, reminder_args()).unwrap_err();
        assert!(!error.never_sent());
    }

    #[test]
    fn outcome_unknown_excludes_a_request_that_never_left() {
        let unsent = RemoteError::new(ErrorKind::Unreachable, "x").unsent();
        for kind in [ErrorKind::Timeout, ErrorKind::Unreachable, ErrorKind::Sql] {
            assert!(outcome_unknown(&RemoteError::new(kind, "x")), "{kind:?}");
            assert!(!outcome_unknown(&RemoteError::new(kind, "x").unsent()));
        }
        assert!(!outcome_unknown(&unsent));
        assert!(!outcome_unknown(&RemoteError::new(ErrorKind::Busy, "x")));
    }

    #[test]
    fn execute_provisioned_creates_a_missing_table_then_inserts_once() {
        let (db, _inner, bodies) = recording_db();
        let insert = "INSERT INTO project_reminders (project, id, body) VALUES (?, ?, ?)";
        let args = vec![
            Cell::Text("p".into()),
            Cell::Text("e1".into()),
            Cell::Text("{}".into()),
        ];
        let result = execute_provisioned(&db, insert, args).unwrap();
        assert_eq!(result.affected_row_count, 1);
        assert_eq!(bodies.lock().unwrap().len(), 3);
        let rows = db
            .execute("SELECT id FROM project_reminders", vec![])
            .unwrap()
            .rows;
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn execute_provisioned_does_not_provision_for_other_errors() {
        let (db, _inner, bodies) = recording_db();
        db.pipeline(&schema_stmts()).unwrap();
        bodies.lock().unwrap().clear();
        let error = execute_provisioned(
            &db,
            "INSERT INTO project_reminders (nope) VALUES (1)",
            vec![],
        )
        .unwrap_err();
        assert!(!missing_table(&error));
        assert_eq!(bodies.lock().unwrap().len(), 1);
    }
}
