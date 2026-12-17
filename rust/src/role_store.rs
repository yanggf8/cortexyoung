//! Storage for `cort role`: append-only role events in the ledger's Turso database.
//! Reads cover the project's alias component and return its project ids; writes go under the
//! current project id, gated on that component (#36: the INSERT re-derives it and refuses when
//! the member set changed since the read), and use the ledger's checked-write rule (insert by
//! id, read the id back when the response is lost).

use crate::memory_store::{
    execute_provisioned, outcome_unknown, pipeline_provisioned, project, Ledger, LedgerError,
    COMPONENT, COMPONENT_CTE,
};
use crate::remote::{Cell, Stmt};
use crate::role::{self, kind_name, Cast, Lease, LeaseState, Placement, RoleEvent, RoleEventKind};
use serde_json::{json, Value};
use std::path::Path;

const INSERT: &str = "INSERT OR IGNORE INTO project_roles (project, id, body) VALUES (?, ?, ?)";
const FIND: &str = "SELECT 1 FROM project_roles WHERE project = ? AND id = ?";

/// `coordinator` is an ordinary role name; §3 hangs the placement and release authority on it.
/// The constant itself lives in `role` now (the proposal core names it too); this is that value.
pub const COORDINATOR: &str = role::COORDINATOR;

/// Who is acting: the session (from `--session` or, later, the hook payload; `default` when
/// neither), this machine's host, and the session profile §4's drift check reads (model from
/// `--model` or the payload; account from `--account`, else `CORT_ACCOUNT`, else the
/// `CLAUDE_CONFIG_DIR` basename, else `default`).
pub struct Identity {
    pub session: String,
    pub host: String,
    pub model: Option<String>,
    pub account: String,
}

impl Identity {
    pub fn new(
        session: Option<&str>,
        model: Option<&str>,
        account: Option<&str>,
    ) -> Result<Self, LedgerError> {
        let session = session
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default")
            .to_string();
        role::validate_session(&session)?;
        let model = model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string);
        if let Some(model) = &model {
            role::validate_identity_field("model", model)?;
        }
        let account = role::resolve_account(
            account,
            std::env::var("CORT_ACCOUNT").ok().as_deref(),
            std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
        );
        role::validate_identity_field("account", &account)?;
        Ok(Identity {
            session,
            host: crate::measure::host_name(),
            model,
            account,
        })
    }
}

/// The component and its role events in ONE statement (#36): the recursive component LEFT
/// JOINs `project_roles`, so the ids and the events are one snapshot — a link that changes
/// while this command runs can never pair the ids of one component with the events of
/// another, whatever lands between two statements of a pipeline. A member without events
/// appears with a NULL body and still names itself in the first column.
pub(crate) fn read_stmt(project: &str) -> Stmt {
    let sql = format!(
        "WITH RECURSIVE {COMPONENT_CTE} SELECT proj.p, r.body FROM proj \
         LEFT JOIN project_roles r ON r.project = proj.p"
    );
    Stmt::new(sql, vec![Cell::Text(project.into())])
}

/// The component's project ids alone (#36): one column, one row per member.
pub(crate) fn component_stmt(project: &str) -> Stmt {
    Stmt::new(COMPONENT.to_string(), vec![Cell::Text(project.into())])
}

pub(crate) fn parse_ids(rows: &[Vec<Cell>]) -> Result<Vec<String>, LedgerError> {
    let mut ids = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(Cell::Text(id)) = row.first() else {
            return Err(LedgerError::Message("invalid remote component row".into()));
        };
        ids.push(id.clone());
    }
    ids.sort();
    ids.dedup();
    Ok(ids)
}

pub(crate) fn parse_rows(rows: &[Vec<Cell>]) -> Result<Vec<RoleEvent>, LedgerError> {
    let mut events = Vec::with_capacity(rows.len());
    for row in rows {
        match row.get(1) {
            // A component member with no events: the NULL body names the member, not an
            // event (#36's LEFT JOIN).
            Some(Cell::Null) | None => continue,
            Some(Cell::Text(body)) => {
                let event = role::parse_event(body)
                    .map_err(|e| LedgerError::Message(format!("invalid remote role row: {e}")))?;
                events.push(event);
            }
            _ => return Err(LedgerError::Message("invalid remote role row".into())),
        }
    }
    Ok(events)
}

/// Every role event of the component. The read carries no `CREATE`: when the server reports a
/// table missing the tables are created and the read repeated, so a fresh database answers with
/// no events rather than an error.
pub fn read_events_with(ledger: &Ledger, project: &str) -> Result<Vec<RoleEvent>, LedgerError> {
    let results = pipeline_provisioned(ledger.db(), &[read_stmt(project)])
        .map_err(|e| LedgerError::Remote(e.kind))?;
    let rows = &results
        .first()
        .ok_or_else(|| LedgerError::Message("missing remote role result".into()))?
        .rows;
    parse_rows(rows)
}

/// Every role event of the component **and** the component's project ids, from ONE statement
/// (#36): the read is the component LEFT JOIN `project_roles`, one snapshot, so the ids and
/// the events can never disagree — a link that appears for the events half and vanishes again
/// cannot pair ids {A} with the events of {A, far} the way two statements of one pipeline
/// could.
pub fn read_events_and_ids_with(
    ledger: &Ledger,
    project: &str,
) -> Result<(Vec<RoleEvent>, Vec<String>), LedgerError> {
    let results = pipeline_provisioned(ledger.db(), &[read_stmt(project)])
        .map_err(|e| LedgerError::Remote(e.kind))?;
    let rows = &results
        .first()
        .ok_or_else(|| LedgerError::Message("missing remote role result".into()))?
        .rows;
    let ids = parse_ids(rows)?;
    let events = parse_rows(rows)?;
    Ok((events, ids))
}

/// The component's project ids alone: the whole network read a plain `define` guards its
/// INSERT against (#36) — it folds no events, so it reads none.
fn read_component_with(ledger: &Ledger, project: &str) -> Result<Vec<String>, LedgerError> {
    let results = pipeline_provisioned(ledger.db(), &[component_stmt(project)])
        .map_err(|e| LedgerError::Remote(e.kind))?;
    let rows = &results
        .first()
        .ok_or_else(|| LedgerError::Message("missing remote component result".into()))?
        .rows;
    parse_ids(rows)
}

/// One project whose roles name a session, with its coordinator lease snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionMatch {
    pub project: String,
    pub coordinator: Option<CoordinatorSnap>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CoordinatorSnap {
    pub host: Option<String>,
    pub state: String,
    pub last_seen: String,
    pub held_by_this_session: bool,
}

/// Every project whose role events or folded leases name `session` (#28): one
/// full-table read of `project_roles`, grouped client-side by project, each
/// component folded on its own. A component that does not decode is isolated and
/// counted, never aborting the read. Read-only.
pub fn session_matches(
    ledger: &Ledger,
    session: &str,
) -> Result<(Vec<SessionMatch>, usize), LedgerError> {
    let results = pipeline_provisioned(
        ledger.db(),
        &[Stmt::new("SELECT project, body FROM project_roles", vec![])],
    )
    .map_err(|e| LedgerError::Remote(e.kind))?;
    let rows = &results
        .first()
        .ok_or_else(|| LedgerError::Message("missing remote role result".into()))?
        .rows;
    let mut by_project: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for row in rows {
        let (Some(Cell::Text(project)), Some(Cell::Text(body))) = (row.first(), row.get(1)) else {
            continue;
        };
        by_project
            .entry(project.clone())
            .or_default()
            .push(body.clone());
    }
    let now = crate::remind_store::now_ns()?;
    let mut matches = Vec::new();
    let mut unreadable = 0usize;
    for (project, bodies) in by_project {
        let mut events = Vec::with_capacity(bodies.len());
        let mut decodes = true;
        for body in &bodies {
            match role::parse_event(body) {
                Ok(event) => events.push(event),
                Err(_) => {
                    decodes = false;
                    break;
                }
            }
        }
        if !decodes {
            unreadable += 1;
            continue;
        }
        let named = events.iter().any(|e| e.session.as_deref() == Some(session));
        let cast = role::fold(events, now);
        let lease_named = cast
            .leases
            .values()
            .any(|l| l.state != LeaseState::Released && l.session == session);
        if !named && !lease_named {
            continue;
        }
        let coordinator = cast
            .leases
            .get(COORDINATOR)
            .filter(|l| l.state != LeaseState::Released)
            .map(|l| CoordinatorSnap {
                host: l.host.clone(),
                state: l.state.as_str().to_string(),
                last_seen: l.last_seen.clone(),
                held_by_this_session: l.session == session,
            });
        matches.push(SessionMatch {
            project,
            coordinator,
        });
    }
    Ok((matches, unreadable))
}

/// The folded component, the fold's `now`, and the component's project ids as this read saw
/// them (#36): every guarded write below compares those ids against the component at its own
/// INSERT.
fn load(ledger: &Ledger, project: &str) -> Result<(Cast, i128, Vec<String>), LedgerError> {
    let (events, ids) = read_events_and_ids_with(ledger, project)?;
    let now = crate::remind_store::now_ns()?;
    Ok((role::fold(events, now), now, ids))
}

pub(crate) fn new_event(
    kind: RoleEventKind,
    seed: &str,
    harness: Option<String>,
) -> Result<RoleEvent, LedgerError> {
    let timestamp = crate::remind_store::now_ns()?;
    let machine = crate::usage::machine_id();
    let digest = crate::memory::hash(
        format!("{}\0{seed}\0{machine}\0{timestamp}", kind_name(kind)).as_bytes(),
    );
    Ok(RoleEvent {
        id: digest[..16].to_string(),
        kind,
        role: None,
        duties: None,
        keeps: None,
        may: None,
        must_not: None,
        answers_to: None,
        if_coordinator_absent: None,
        deputy: None,
        model: None,
        account: None,
        host_kind: None,
        stale_after: None,
        priority: None,
        quote: None,
        host: None,
        session: None,
        why: None,
        by: None,
        as_human: None,
        recorded_at: timestamp.to_string(),
        recorded_machine: Some(machine.to_string()),
        recorded_machine_source: Some(crate::usage::machine_id_source().to_string()),
        harness,
    })
}

/// #36's guarded INSERT statement, shared by `write_event` and `insert_stmt` (hook-sleep's end
/// pipeline): the row lands only while the component of `project` has exactly `ids` as its
/// members. Same member count and every member one of the read ids — the component at the
/// write is exactly the one the decision was read from. The ids are bound as parameters,
/// never spliced; the count is their own length.
fn guarded_insert_sql(project: &str, id: &str, body: &str, ids: &[String]) -> (String, Vec<Cell>) {
    let placeholders = vec!["?"; ids.len()].join(", ");
    let sql = format!(
        "WITH RECURSIVE {COMPONENT_CTE} INSERT OR IGNORE INTO project_roles \
         (project, id, body) SELECT ?, ?, ? WHERE (SELECT COUNT(*) FROM proj) = ? \
         AND (SELECT COUNT(*) FROM proj WHERE p IN ({placeholders})) = {}",
        ids.len()
    );
    let mut args = vec![
        // The CTE's seed comes first in the SQL text, so it binds first.
        Cell::Text(project.into()),
        Cell::Text(project.into()),
        Cell::Text(id.into()),
        Cell::Text(body.into()),
        Cell::Int(ids.len() as i64),
    ];
    args.extend(ids.iter().map(|id| Cell::Text(id.clone())));
    (sql, args)
}

/// The end pipeline's role INSERT (#36 r2): `ids` from the same read that chose the writes —
/// hook-sleep's own role read — gates the row, and a zero affected-row count means the
/// release did not land.
pub(crate) fn insert_stmt(
    project: &str,
    event: &RoleEvent,
    ids: Option<&[String]>,
) -> Result<Stmt, LedgerError> {
    let body = serde_json::to_string(event).map_err(|e| LedgerError::Message(e.to_string()))?;
    let (sql, args) = match ids {
        None => (
            INSERT.to_string(),
            vec![
                Cell::Text(project.into()),
                Cell::Text(event.id.clone()),
                Cell::Text(body),
            ],
        ),
        Some(ids) => guarded_insert_sql(project, &event.id, &body, ids),
    };
    Ok(Stmt::new(sql, args))
}

pub(crate) fn find_stmt(project: &str, id: &str) -> Stmt {
    Stmt::new(
        FIND,
        vec![Cell::Text(project.into()), Cell::Text(id.into())],
    )
}

/// Insert one event by id. `ids` is the component's project ids as the decision's read saw
/// them (#36): the INSERT re-derives the current component inside the same statement and lets
/// the row land only while it has exactly those members, so a project link another machine
/// removed or added between the read and this write refuses here (`reference_moved`) instead
/// of landing beside rows the decision can no longer reach. `None` is the one ungated write:
/// a `lost_claim` withdrawal, which must always be able to land beside the claim this command
/// has just written in the same project. Zero affected rows are told apart by reading the
/// event id back — an id already in the table keeps today's message, an absent id is the
/// refusal — and a lost response is still settled by reading the id back.
fn write_event(
    ledger: &Ledger,
    project: &str,
    event: &RoleEvent,
    ids: Option<&[String]>,
) -> Result<(), LedgerError> {
    let body = serde_json::to_string(event).map_err(|e| LedgerError::Message(e.to_string()))?;
    let already_exists = || {
        LedgerError::Message(format!(
            "role event {} already exists; nothing was written",
            event.id
        ))
    };
    let (sql, args) = match ids {
        None => (
            INSERT.to_string(),
            vec![
                Cell::Text(project.into()),
                Cell::Text(event.id.clone()),
                Cell::Text(body),
            ],
        ),
        Some(ids) => guarded_insert_sql(project, &event.id, &body, ids),
    };
    match execute_provisioned(ledger.db(), &sql, args) {
        Ok(result) if result.affected_row_count == 1 => Ok(()),
        Ok(result) if result.affected_row_count == 0 => {
            if ids.is_none() {
                return Err(already_exists());
            }
            match ledger.db().execute(
                FIND,
                vec![Cell::Text(project.into()), Cell::Text(event.id.clone())],
            ) {
                Ok(found) if !found.rows.is_empty() => Err(already_exists()),
                Ok(_) => Err(LedgerError::Refused {
                    code: "reference_moved",
                    message: format!(
                        "the project link changed while this command ran; role event {} was not written; nothing was written; run it again",
                        event.id
                    ),
                    detail: json!({"event": event.id, "kind": kind_name(event.kind)}),
                }),
                Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
            }
        }
        Ok(_) => Err(LedgerError::Message(
            "insert affected more than one row".into(),
        )),
        Err(error) if outcome_unknown(&error) => match ledger.db().execute(
            FIND,
            vec![Cell::Text(project.into()), Cell::Text(event.id.clone())],
        ) {
            Ok(found) if !found.rows.is_empty() => Ok(()),
            Ok(_) => Err(LedgerError::NotRecorded { kind: error.kind }),
            Err(_) => Err(LedgerError::OutcomeUnknown {
                id: event.id.clone(),
                key: event.role.clone(),
                kind: error.kind,
            }),
        },
        Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
    }
}

/// The refusal when the component this command read is not the one its caller's decision was
/// read from (#36 r2): wake decides from its own cast, then claims or renews; a link that
/// changed between the two reads must not let the write land on a component wake never saw.
/// Nothing was written.
fn component_moved(expected: Option<&[String]>, read: &[String]) -> Option<LedgerError> {
    let expected = expected?;
    (expected != read).then(|| {
        LedgerError::Refused {
            code: "reference_moved",
            message: "the project link changed between the read that chose this action and this command's own read; nothing was written; run it again".into(),
            detail: json!({"expected": expected, "read": read}),
        }
    })
}

/// §3's authority: only a session holding the live `coordinator` lease, or `--as human`
/// (recorded, not verified), may assign, unassign, or release another session's lease.
fn authority(cast: &Cast, session: &str, as_human: Option<&str>) -> Result<(), LedgerError> {
    if as_human == Some("human") {
        return Ok(());
    }
    let coordinator_live = cast
        .leases
        .get(COORDINATOR)
        .is_some_and(|l| l.state == LeaseState::Live && l.session == session);
    if coordinator_live {
        return Ok(());
    }
    Err(LedgerError::Refused {
        code: "role_not_permitted",
        message: format!(
            "only the live {COORDINATOR} lease or --as human may do this; session {session} holds neither"
        ),
        detail: json!({"session": session}),
    })
}

/// #19 §2's refusal for an agent-proposal write the guards turned away. It keeps its own code and
/// exits non-zero through `role_error`, so an accept line's `&&` chain stops at the first refused
/// step and nothing after it runs.
fn proposal_refused(message: String, detail: Value) -> LedgerError {
    LedgerError::Refused {
        code: "role_proposal_refused",
        message,
        detail,
    }
}

/// The §2 guard-(a) refusal, naming the holder: an agent proposal never takes over a lease, live
/// or stale.
fn proposal_held_refusal(role_name: &str, lease: &Lease) -> LedgerError {
    let host = lease.host.as_deref().unwrap_or("-");
    proposal_refused(
        format!(
            "role {role_name} is held {} by {} on {host} (last seen {}); an agent proposal never takes over a lease",
            lease.state.as_str(),
            lease.session,
            lease.last_seen
        ),
        json!({
            "role": role_name,
            "holder": lease.session,
            "holder_host": lease.host,
            "last_seen": lease.last_seen,
            "state": lease.state.as_str(),
        }),
    )
}

/// The hosts other than `own` that carry `role` (empty when none does).
fn foreign_hosts(cast: &Cast, role: &str, own: &str) -> Vec<String> {
    cast.placements
        .iter()
        .filter(|p| p.role == role && p.host != own)
        .map(|p| p.host.clone())
        .collect()
}

/// The re-read after a write failed: the event may well have landed, so it is never "not written"
/// (#19 §13.1). The one mapping `settle_claim` has always used, kept once.
fn committed_unverified(id: &str, error: LedgerError) -> LedgerError {
    match error {
        LedgerError::Remote(kind) | LedgerError::NotRecorded { kind } => {
            LedgerError::CommittedUnverified {
                id: id.to_string(),
                kind,
                detail: None,
            }
        }
        other => LedgerError::CommittedUnverified {
            id: id.to_string(),
            kind: crate::remote::ErrorKind::Sql,
            detail: Some(match other {
                LedgerError::Message(message) => message,
                other => format!("{other:?}"),
            }),
        },
    }
}

fn lease_json(lease: &Lease) -> Value {
    let mut value = json!({
        "role": lease.role,
        "session": lease.session,
        "host": lease.host,
        "model": lease.model,
        "harness": lease.harness,
        "account": lease.account,
        "claimed_at": lease.claimed_at,
        "last_seen": lease.last_seen,
        "expires_at": lease.expires_at,
        "state": lease.state,
        "ended_with_sleep": lease.ended_with_sleep,
    });
    if !lease.drift.is_empty() {
        value["drift"] = json!(lease.drift);
    }
    value
}

fn hosts_of(cast: &Cast, role: &str) -> Vec<String> {
    cast.placements
        .iter()
        .filter(|p| p.role == role)
        .map(|p| p.host.clone())
        .collect()
}

/// One role as `cort role show <role>` prints it: the card (or `defined: false`), the hosts it is
/// assigned to, and its lease when one stands.
fn role_json(cast: &Cast, role: &str) -> Value {
    let mut value = match cast.definitions.get(role) {
        Some(definition) => serde_json::to_value(definition).unwrap_or(Value::Null),
        None => json!({"role": role, "defined": false}),
    };
    if cast.proposed_definitions.contains(role) {
        value["as"] = json!(role::AGENT_PROPOSAL);
    }
    value["assigned_hosts"] = json!(hosts_of(cast, role));
    // A released lease holds nobody, so it is not a lease to show; `who` omits it the same way.
    if let Some(lease) = cast
        .leases
        .get(role)
        .filter(|l| l.state != LeaseState::Released)
    {
        value["lease"] = lease_json(lease);
    }
    value
}

pub fn define(
    root: &Path,
    args: role::DefineArgs,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    define_with(root, args, harness, &Ledger::open()?)
}

pub fn define_with(
    root: &Path,
    args: role::DefineArgs,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    role::validate_define(&args)?;
    let project = project(root)?;
    // #19 §2: an agent-proposal define is allowed only when the role is not yet defined, and the
    // store re-reads after writing, as claim does (§13.1).
    let agent = args.as_human.as_deref() == Some(role::AGENT_PROPOSAL);
    let ids = if agent {
        let (cast, _, ids) = load(ledger, &project).map_err(crate::remind_store::not_recorded)?;
        if cast.definitions.contains_key(&args.role) {
            return Err(proposal_refused(
                format!(
                    "role {} is already defined; an agent proposal may define only a role with no card",
                    args.role
                ),
                json!({"role": args.role}),
            ));
        }
        ids
    } else {
        // A plain define has no refusal logic to read events for, but #36's guard still needs
        // the component: this one statement is its whole network read.
        read_component_with(ledger, &project)?
    };
    let mut event = new_event(RoleEventKind::Define, &args.role, harness)?;
    event.role = Some(args.role.clone());
    event.duties = args.duties;
    event.keeps = args.keeps;
    event.may = args.may;
    event.must_not = args.must_not;
    event.answers_to = args.answers_to;
    event.if_coordinator_absent = args.if_coordinator_absent;
    event.deputy = args.deputy.then_some(true);
    event.model = args.model;
    event.account = args.account;
    event.host_kind = args.host_kind;
    event.stale_after = args.stale_after;
    event.priority = args.priority;
    event.quote = args.quote;
    event.as_human = args.as_human;
    write_event(ledger, &project, &event, Some(&ids))?;
    if agent {
        // A failed re-read is CommittedUnverified, never "not written"; a re-read whose winning
        // definition is not this event means a racing define landed first and the fold ignored
        // ours, so the answer names what stands.
        let (cast, _, _) =
            load(ledger, &project).map_err(|e| committed_unverified(&event.id, e))?;
        let definition = cast
            .definitions
            .get(&args.role)
            .filter(|d| d.definition_id == event.id);
        let Some(definition) = definition else {
            return Err(proposal_refused(
                format!(
                    "role {} stands from a racing definition; role event {} was written and the fold ignores it",
                    args.role, event.id
                ),
                json!({"role": args.role, "event": event.id}),
            ));
        };
        let definition = serde_json::to_value(definition).unwrap_or(Value::Null);
        let mut out = json!({"outcome": "defined", "definition": definition});
        if let Some(hint) = coordinator_hint(&args.role) {
            out["hint"] = json!(hint);
        }
        return Ok(out);
    }
    // A define has no refusal logic, so the event itself is the whole truth; folding it alone
    // answers without a second network round trip.
    let now = crate::remind_store::now_ns()?;
    let cast = role::fold(vec![event.clone()], now);
    let definition = cast
        .definitions
        .get(&args.role)
        .map(|d| serde_json::to_value(d).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    let mut out = json!({"outcome": "defined", "definition": definition});
    if let Some(hint) = coordinator_hint(&args.role) {
        out["hint"] = json!(hint);
    }
    Ok(out)
}

/// A name that mentions `coordinator` without being it defines a plain role: only the role named
/// exactly `coordinator` carries the coordinator lease and its authority.
pub fn coordinator_hint(role_name: &str) -> Option<String> {
    (role_name != COORDINATOR && role_name.contains(COORDINATOR)).then(|| {
        format!(
            "the coordinator lease and its authority belong only to the role named exactly `{COORDINATOR}`; `{role_name}` is an ordinary role"
        )
    })
}

/// `cort role undefine`: remove a role's card. Authority is assign's; refused (nothing written)
/// unless the role is defined and has no placement and no lease that is not released.
pub fn undefine(
    root: &Path,
    role_name: &str,
    identity: &Identity,
    as_human: Option<&str>,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    undefine_with(
        root,
        role_name,
        identity,
        as_human,
        harness,
        &Ledger::open()?,
    )
}

pub fn undefine_with(
    root: &Path,
    role_name: &str,
    identity: &Identity,
    as_human: Option<&str>,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    role::check_role_name(role_name)?;
    // #19 §13.4: an agent proposal may never undefine, whatever lease its session holds.
    if as_human == Some(role::AGENT_PROPOSAL) {
        return Err(LedgerError::Refused {
            code: "role_not_permitted",
            message: format!(
                "an agent proposal may not undefine {role_name}; removing a card is the human's"
            ),
            detail: json!({"role": role_name}),
        });
    }
    let project = project(root)?;
    let (cast, _, ids) = load(ledger, &project).map_err(crate::remind_store::not_recorded)?;
    authority(&cast, &identity.session, as_human)?;
    if !cast.definitions.contains_key(role_name) {
        return Err(LedgerError::Refused {
            code: "role_not_defined",
            message: format!("role {role_name} is not defined; there is no card to remove"),
            detail: json!({"role": role_name}),
        });
    }
    let hosts = hosts_of(&cast, role_name);
    let holder = held(&cast, role_name).filter(|l| l.state != LeaseState::Released);
    if !hosts.is_empty() || holder.is_some() {
        let mut parts = Vec::new();
        if !hosts.is_empty() {
            parts.push(format!(
                "assigned to host{} {} (cort role unassign {role_name} --host <host>)",
                if hosts.len() == 1 { "" } else { "s" },
                hosts.join(", ")
            ));
        }
        if let Some(lease) = holder {
            parts.push(format!(
                "held {} by session {} (cort role release {role_name} --holder {})",
                lease.state.as_str(),
                lease.session,
                lease.session
            ));
        }
        return Err(LedgerError::Refused {
            code: "role_undefine_blocked",
            message: format!("role {role_name} cannot be undefined: {}", parts.join("; ")),
            detail: json!({
                "role": role_name,
                "assigned_hosts": hosts,
                "holder": holder.map(|l| json!({"session": l.session, "state": l.state.as_str()})),
            }),
        });
    }
    let mut event = new_event(RoleEventKind::Undefine, role_name, harness)?;
    event.role = Some(role_name.to_string());
    event.session = Some(identity.session.clone());
    if let Some(as_human) = as_human {
        event.as_human = Some(as_human.to_string());
    }
    write_event(ledger, &project, &event, Some(&ids))?;
    Ok(json!({"outcome": "undefined", "role": role_name, "event": event.id}))
}

/// The `placements` array `show` carries: one entry per standing placement, optionally
/// filtered to one role. #19 §13.3: an agent-proposal placement says so on its own entry, so
/// `assigned_hosts` stays the pinned string array it always was.
fn placements_json(cast: &Cast, only_role: Option<&str>) -> Value {
    json!(cast
        .placements
        .iter()
        .filter(|p| only_role.is_none_or(|role| p.role == role))
        .map(|p| {
            let mut entry = json!({"role": p.role, "host": p.host});
            if cast.proposed_placements.contains(p) {
                entry["as"] = json!(role::AGENT_PROPOSAL);
            }
            entry
        })
        .collect::<Vec<_>>())
}

pub fn show(root: &Path, role_name: Option<&str>) -> Result<Value, LedgerError> {
    show_with(root, role_name, &Ledger::open()?)
}

pub fn show_with(
    root: &Path,
    role_name: Option<&str>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    if let Some(name) = role_name {
        // The name rule needs no network, so it is refused before the read.
        role::check_role_name(name)?;
    }
    let project = project(root)?;
    let (cast, _, _) = load(ledger, &project)?;
    match role_name {
        // #19 r2: the single-role form carries the same top-level `placements` array as the
        // list form (filtered to this role), so the lean `assigned` line can mark an
        // agent-proposal host; `assigned_hosts` stays the pinned plain string array.
        Some(name) => Ok(json!({
            "project_id": project,
            "role": role_json(&cast, name),
            "placements": placements_json(&cast, Some(name)),
        })),
        None => {
            // The cast list covers every named role: defined, placed, or held (live or stale). A
            // released lease holds nobody, so it names no role here.
            let mut names: std::collections::BTreeSet<&str> =
                cast.definitions.keys().map(String::as_str).collect();
            for placement in &cast.placements {
                names.insert(placement.role.as_str());
            }
            for lease in cast.leases.values() {
                if lease.state != LeaseState::Released {
                    names.insert(lease.role.as_str());
                }
            }
            Ok(json!({
                "project_id": project,
                "roles": names.iter().map(|n| role_json(&cast, n)).collect::<Vec<_>>(),
                "placements": placements_json(&cast, None),
            }))
        }
    }
}

/// `cort role who`: every standing lease (live or stale), never a released one. The `-f json`
/// payload is the pinned machine contract (#23, `docs/memory.md` "Roles, placement and
/// leases"): `{project_id, holders}`, holders sorted by role, unknown identity fields null.
pub fn who(root: &Path) -> Result<Value, LedgerError> {
    who_with(root, &Ledger::open()?)
}

pub fn who_with(root: &Path, ledger: &Ledger) -> Result<Value, LedgerError> {
    let project = project(root)?;
    let (cast, _, _) = load(ledger, &project)?;
    let holders: Vec<Value> = cast
        .leases
        .values()
        .filter(|l| l.state != LeaseState::Released)
        .map(lease_json)
        .collect();
    Ok(json!({"project_id": project, "holders": holders}))
}

#[allow(clippy::too_many_arguments)]
fn placement_write(
    root: &Path,
    kind: RoleEventKind,
    role_name: &str,
    host: &str,
    identity: &Identity,
    as_human: Option<&str>,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    role::check_role_name(role_name)?;
    role::validate_host(host)?;
    // #19 §13.4: an agent proposal may assign — under §2's own checks, never `authority()` —
    // but never unassign. The refusal needs no read, so it precedes one.
    if as_human == Some(role::AGENT_PROPOSAL) && kind == RoleEventKind::Unassign {
        return Err(LedgerError::Refused {
            code: "role_not_permitted",
            message: format!(
                "an agent proposal may not unassign {role_name} from {host}; moving a placement is the human's"
            ),
            detail: json!({"role": role_name, "host": host}),
        });
    }
    let project = project(root)?;
    let (cast, _, ids) = load(ledger, &project).map_err(crate::remind_store::not_recorded)?;
    if as_human == Some(role::AGENT_PROPOSAL) {
        return proposal_assign(
            ledger, &project, &cast, &ids, role_name, host, identity, harness,
        );
    }
    authority(&cast, &identity.session, as_human)?;
    let mut event = new_event(kind, &format!("{role_name}\0{host}"), harness)?;
    event.role = Some(role_name.to_string());
    event.host = Some(host.to_string());
    event.session = Some(identity.session.clone());
    if let Some(as_human) = as_human {
        event.as_human = Some(as_human.to_string());
    }
    write_event(ledger, &project, &event, Some(&ids))?;
    let outcome = match kind {
        RoleEventKind::Assign => "assigned",
        _ => "unassigned",
    };
    Ok(json!({"outcome": outcome, "role": role_name, "host": host, "event": event.id}))
}

/// An agent-proposal `assign` (#19 §2, §13.1): it never goes through `authority()`. The host must
/// be this machine's hostname, the session must hold the role's live lease, and no other host may
/// carry the role; anything else is `role_proposal_refused`, naming the blocker. After the write
/// the store re-reads as claim does, so a race the fold's guard ignores is reported instead of a
/// silent "assigned", and a failed re-read is `CommittedUnverified`.
#[allow(clippy::too_many_arguments)]
fn proposal_assign(
    ledger: &Ledger,
    project: &str,
    cast: &Cast,
    ids: &[String],
    role_name: &str,
    host: &str,
    identity: &Identity,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    if host != identity.host {
        return Err(proposal_refused(
            format!(
                "host {host} is not this machine ({}); an agent proposal assigns only its own host",
                identity.host
            ),
            json!({"role": role_name, "host": host, "own_host": identity.host}),
        ));
    }
    match cast
        .leases
        .get(role_name)
        .filter(|l| l.state != LeaseState::Released)
    {
        Some(lease) if lease.state == LeaseState::Live && lease.session == identity.session => {}
        Some(lease) if lease.session == identity.session => {
            return Err(proposal_refused(
                format!(
                    "session {} holds only a stale lease on {role_name} (last seen {}); renew it before assigning",
                    identity.session, lease.last_seen
                ),
                json!({"role": role_name, "state": lease.state.as_str()}),
            ));
        }
        Some(lease) => return Err(proposal_held_refusal(role_name, lease)),
        None => {
            return Err(proposal_refused(
                format!(
                    "session {} does not hold a lease on {role_name}; claim it first (the accept line's claim step)",
                    identity.session
                ),
                json!({"role": role_name, "session": identity.session}),
            ));
        }
    }
    let foreign = foreign_hosts(cast, role_name, &identity.host);
    if !foreign.is_empty() {
        return Err(proposal_refused(
            format!(
                "role {role_name} is carried by host {}; an agent proposal never moves another host's placement",
                foreign.join(", ")
            ),
            json!({"role": role_name, "blocking_hosts": foreign}),
        ));
    }
    let mut event = new_event(
        RoleEventKind::Assign,
        &format!("{role_name}\0{host}"),
        harness,
    )?;
    event.role = Some(role_name.to_string());
    event.host = Some(host.to_string());
    event.session = Some(identity.session.clone());
    event.as_human = Some(role::AGENT_PROPOSAL.to_string());
    write_event(ledger, project, &event, Some(ids))?;
    let (after, _, _) = load(ledger, project).map_err(|e| committed_unverified(&event.id, e))?;
    let placement = Placement {
        role: role_name.to_string(),
        host: host.to_string(),
    };
    if !after.placements.contains(&placement) {
        return Err(proposal_refused(
            format!(
                "role event {} was written but a racing placement stands instead; nothing was assigned here and nothing needs unassigning",
                event.id
            ),
            json!({"role": role_name, "event": event.id}),
        ));
    }
    Ok(json!({"outcome": "assigned", "role": role_name, "host": host, "event": event.id}))
}

pub fn assign(
    root: &Path,
    role_name: &str,
    host: &str,
    identity: &Identity,
    as_human: Option<&str>,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    assign_with(
        root,
        role_name,
        host,
        identity,
        as_human,
        harness,
        &Ledger::open()?,
    )
}

pub fn assign_with(
    root: &Path,
    role_name: &str,
    host: &str,
    identity: &Identity,
    as_human: Option<&str>,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    placement_write(
        root,
        RoleEventKind::Assign,
        role_name,
        host,
        identity,
        as_human,
        harness,
        ledger,
    )
}

pub fn unassign(
    root: &Path,
    role_name: &str,
    host: &str,
    identity: &Identity,
    as_human: Option<&str>,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    unassign_with(
        root,
        role_name,
        host,
        identity,
        as_human,
        harness,
        &Ledger::open()?,
    )
}

pub fn unassign_with(
    root: &Path,
    role_name: &str,
    host: &str,
    identity: &Identity,
    as_human: Option<&str>,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    placement_write(
        root,
        RoleEventKind::Unassign,
        role_name,
        host,
        identity,
        as_human,
        harness,
        ledger,
    )
}

fn held<'a>(cast: &'a Cast, role: &str) -> Option<&'a Lease> {
    cast.leases.get(role)
}

/// §3's `role_held` refusal: the holder, its host and its last seen, nothing written.
fn role_held(role_name: &str, lease: &Lease) -> LedgerError {
    let host = lease.host.as_deref().unwrap_or("-");
    LedgerError::Refused {
        code: "role_held",
        message: format!(
            "role {role_name} is held {} by {} on {host} (last seen {})",
            lease.state.as_str(),
            lease.session,
            lease.last_seen
        ),
        detail: json!({
            "role": role_name,
            "holder": lease.session,
            "holder_host": lease.host,
            "last_seen": lease.last_seen,
            "state": lease.state.as_str(),
        }),
    }
}

pub fn claim(
    root: &Path,
    role_name: &str,
    identity: &Identity,
    as_human: Option<&str>,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    claim_with(
        root,
        role_name,
        identity,
        as_human,
        harness,
        &Ledger::open()?,
    )
}

pub(crate) fn build_release_event(
    role_name: &str,
    session: &str,
    why: &str,
    harness: Option<String>,
) -> Result<RoleEvent, LedgerError> {
    let mut release = new_event(
        RoleEventKind::Release,
        &format!("{role_name}\0{session}"),
        harness,
    )?;
    release.role = Some(role_name.to_string());
    release.session = Some(session.to_string());
    release.why = Some(why.to_string());
    Ok(release)
}

/// Append a `release` for `session`'s tenure in `role`, as a loser or a superseded holder does.
/// `ids` is #36's component guard; a `lost_claim` withdrawal passes `None` (it must land
/// beside the claim this command just wrote), every other release is gated.
fn write_release(
    ledger: &Ledger,
    project: &str,
    role_name: &str,
    session: &str,
    why: &str,
    ids: Option<&[String]>,
) -> Result<(), LedgerError> {
    let release = build_release_event(role_name, session, why, None)?;
    write_event(ledger, project, &release, ids)
}

/// The claim `id` is in the table and nothing releases it: the error a failed loser release owes,
/// naming the command that withdraws it. Never `NotRecorded`, which would say nothing was written.
/// How a failed release is spoken of: an `OutcomeUnknown` may have landed, so it is never "not written".
fn release_outcome(cause: &LedgerError) -> String {
    match cause {
        LedgerError::OutcomeUnknown { id, kind, .. } => format!(
            "may or may not have been written (outcome unknown, release event {id}, {kind:?})"
        ),
        other => format!("was not written ({other:?})"),
    }
}

/// The claim `id` is in the table and its release failed. `release_works` says whether this session
/// still holds the role (then `cort role release` withdraws it); otherwise, or when the release's
/// outcome is unknown, the one true command is `cort role who`.
fn unreleased_claim(
    id: &str,
    role_name: &str,
    session: &str,
    cause: &LedgerError,
    release_works: bool,
) -> LedgerError {
    let next = if release_works && !matches!(cause, LedgerError::OutcomeUnknown { .. }) {
        format!("run `cort role release {role_name} --session {session}` to withdraw it")
    } else {
        "run `cort role who` first to see whether it still stands".to_string()
    };
    LedgerError::Message(format!(
        "role event {id} (the claim of {role_name}) IS written; its release {}; {next}",
        release_outcome(cause)
    ))
}

/// A claim written and then withdrawn: the refusal keeps its code and says what was written.
fn withdrawn(error: LedgerError, id: &str) -> LedgerError {
    match error {
        LedgerError::Refused {
            code,
            message,
            detail,
        } => LedgerError::Refused {
            code,
            message: format!(
                "{message}; claim event {id} and its lost_claim release were written; this session holds nothing new"
            ),
            detail,
        },
        other => other,
    }
}

/// The loser's claim `id` is in the table and its release failed. The role is held by another
/// session, so `release` would refuse (`role_not_held`); no command is offered. The fold never
/// gives a claim against a live holder the lease, so the dead claim changes nothing.
fn lost_claim_unreleased(id: &str, role_name: &str, cause: &LedgerError) -> LedgerError {
    let release = match cause {
        LedgerError::OutcomeUnknown { .. } => format!("its release {}", release_outcome(cause)),
        other => format!("its release could not be written ({other:?})"),
    };
    LedgerError::Message(format!(
        "role event {id} (the claim of {role_name}) IS written, lost, and {release}; it is harmless either way: the fold never gives a claim against a live holder the lease, so no release is needed"
    ))
}

/// A write after `released` stale roles were already released: say what was written.
/// Every error kind keeps what it said: a refusal keeps its code and gains the note, a message
/// gains the note, anything else is wrapped with its own kind spelled out.
fn after_releases(released: &[String], what: &str, error: LedgerError) -> LedgerError {
    if released.is_empty() {
        return error;
    }
    let note = format!(
        "the release of {} (superseded_by_claim) WAS written",
        released.join(", ")
    );
    match error {
        LedgerError::NotRecorded { kind } => LedgerError::Message(format!(
            "{note}; {what} was not ({kind:?}); run `cort role who` before re-running"
        )),
        LedgerError::Refused {
            code,
            message,
            detail,
        } => LedgerError::Refused {
            code,
            message: format!("{message}; {note}"),
            detail,
        },
        LedgerError::Message(message) => LedgerError::Message(format!("{message}; {note}")),
        other => LedgerError::Message(format!(
            "{note}; {what} failed ({other:?}); run `cort role who` before re-running"
        )),
    }
}

fn second_role_refusal(identity: &Identity, role_name: &str, held: &str) -> LedgerError {
    LedgerError::Refused {
        code: "role_not_permitted",
        message: format!(
            "session {} already holds role {held}; release it before claiming {role_name}",
            identity.session
        ),
        detail: json!({"role": role_name, "held": held}),
    }
}

pub fn claim_with(
    root: &Path,
    role_name: &str,
    identity: &Identity,
    as_human: Option<&str>,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    claim_with_ids(root, role_name, identity, as_human, harness, ledger, None)
}

/// #36 r2: `expected` is the component a caller read before deciding (wake's own cast read,
/// the same statement and trip); the claim's own read seeing different members means the link
/// changed under that decision, and the claim refuses before writing anything. The CLI
/// `cort role claim` passes `None`: its decision and its read are one request.
#[allow(clippy::too_many_arguments)]
pub(crate) fn claim_with_ids(
    root: &Path,
    role_name: &str,
    identity: &Identity,
    as_human: Option<&str>,
    harness: Option<String>,
    ledger: &Ledger,
    expected: Option<&[String]>,
) -> Result<Value, LedgerError> {
    role::check_role_name(role_name)?;
    let project = project(root)?;
    let (cast, _, ids) = load(ledger, &project).map_err(crate::remind_store::not_recorded)?;
    if let Some(moved) = component_moved(expected, &ids) {
        return Err(moved);
    }
    // §3: a session never holds two roles. A live lease on another role refuses the claim; a
    // stale one is ended first (a `release`, so the fold cannot hand it back on a later renew).
    let others: Vec<&Lease> = cast
        .held_by(&identity.session)
        .into_iter()
        .filter(|l| l.role != role_name)
        .collect();
    if let Some(live) = others.iter().find(|l| l.state == LeaseState::Live) {
        // #19 r2: under `--as agent-proposal` this pre-write refusal carries the proposal code,
        // matching `settle_claim`'s concurrent-race branch.
        return Err(if as_human == Some(role::AGENT_PROPOSAL) {
            proposal_refused(
                format!(
                    "session {} already holds the live {} lease; an agent proposal may not also claim {role_name}",
                    identity.session, live.role
                ),
                json!({"role": role_name, "held": live.role}),
            )
        } else {
            second_role_refusal(identity, role_name, &live.role)
        });
    }
    // #19 §2 guard (a) and §13.2: an agent-proposal claim refuses any unreleased lease of another
    // session — a stale one is never taken over, because a takeover still needs a human — and is
    // refused before writing when another host carries the role.
    if as_human == Some(role::AGENT_PROPOSAL) {
        if let Some(lease) = held(&cast, role_name)
            .filter(|l| l.state != LeaseState::Released && l.session != identity.session)
        {
            return Err(proposal_held_refusal(role_name, lease));
        }
        let foreign = foreign_hosts(&cast, role_name, &identity.host);
        if !foreign.is_empty() {
            return Err(proposal_refused(
                format!(
                    "role {role_name} is carried by host {}; an agent proposal claims only a role this machine may take",
                    foreign.join(", ")
                ),
                json!({"role": role_name, "blocking_hosts": foreign}),
            ));
        }
    }
    // A live lease held by another session refuses the claim; a stale one is a takeover.
    let takeover = if as_human == Some(role::AGENT_PROPOSAL) {
        None
    } else {
        match held(&cast, role_name) {
            Some(lease) if lease.state == LeaseState::Live && lease.session != identity.session => {
                return Err(role_held(role_name, lease));
            }
            Some(lease)
                if lease.state == LeaseState::Stale && lease.session != identity.session =>
            {
                Some(json!({
                    "previous_holder": lease.session,
                    "host": lease.host,
                    "last_seen": lease.last_seen,
                    "ended_with_sleep": lease.ended_with_sleep,
                }))
            }
            _ => None,
        }
    };
    let mut released: Vec<String> = Vec::new();
    for stale in &others {
        write_release(
            ledger,
            &project,
            &stale.role,
            &identity.session,
            "superseded_by_claim",
            Some(&ids),
        )
        .map_err(|e| after_releases(&released, &format!("the release of {}", stale.role), e))?;
        released.push(stale.role.clone());
    }
    let mut event = new_event(
        RoleEventKind::Claim,
        &format!("{role_name}\0{}", identity.session),
        harness,
    )
    .map_err(|e| after_releases(&released, &format!("the claim of {role_name}"), e))?;
    event.role = Some(role_name.to_string());
    event.session = Some(identity.session.clone());
    event.host = Some(identity.host.clone());
    event.model = identity.model.clone();
    event.account = Some(identity.account.clone());
    if let Some(as_human) = as_human {
        event.as_human = Some(as_human.to_string());
    }
    write_event(ledger, &project, &event, Some(&ids))
        .map_err(|e| after_releases(&released, &format!("the claim of {role_name}"), e))?;
    settle_claim(
        ledger, &project, role_name, identity, as_human, &event.id, takeover,
    )
    .map_err(|e| after_releases(&released, "the rest of the claim", e))
}

/// Everything after the claim row is in the table. Every exit of it passes through one
/// `after_releases` in `claim_with`, so the pre-claim releases are named once, not five times.
#[allow(clippy::too_many_arguments)]
fn settle_claim(
    ledger: &Ledger,
    project: &str,
    role_name: &str,
    identity: &Identity,
    as_human: Option<&str>,
    event_id: &str,
    takeover: Option<Value>,
) -> Result<Value, LedgerError> {
    // Concurrency: claim writes, then re-reads and folds in event order; a claim that arrived
    // while another session's lease was live is rejected by the fold, and its writer withdraws
    // it with a release and reports `role_held` (an agent-proposal claim reports
    // `role_proposal_refused`, #19 §13.2). The write is confirmed, so a re-read that fails is a
    // committed-but-unverified claim, never "nothing was written".
    let (after, _, after_ids) =
        load(ledger, project).map_err(|e| committed_unverified(event_id, e))?;
    let winner = held(&after, role_name).filter(|l| l.state != LeaseState::Released);
    match winner {
        Some(lease) if lease.session == identity.session => {
            // A concurrent claim of this session's own on another role may have landed between
            // the read and the write: the new claim goes back and the refusal names the role.
            // A stale one is ended like the pre-claim check ends it, so renew never refreshes two.
            let others: Vec<(String, LeaseState)> = after
                .held_by(&identity.session)
                .into_iter()
                .filter(|l| l.role != role_name)
                .map(|l| (l.role.clone(), l.state))
                .collect();
            if let Some((other, _)) = others.iter().find(|(_, s)| *s == LeaseState::Live) {
                // #36's ungated write: the withdrawal of the claim this command just wrote.
                write_release(
                    ledger,
                    project,
                    role_name,
                    &identity.session,
                    "lost_claim",
                    None,
                )
                .map_err(|e| unreleased_claim(event_id, role_name, &identity.session, &e, true))?;
                return Err(withdrawn(
                    if as_human == Some(role::AGENT_PROPOSAL) {
                        // #19 §13.2: a losing agent-proposal claim reports the proposal refusal,
                        // whichever race it lost.
                        proposal_refused(
                            format!(
                                "session {} already holds the live {other} lease; an agent proposal may not also claim {role_name}",
                                identity.session
                            ),
                            json!({"role": role_name, "held": other}),
                        )
                    } else {
                        second_role_refusal(identity, role_name, other)
                    },
                    event_id,
                ));
            }
            let mut done: Vec<&str> = Vec::new();
            for (other, _) in &others {
                write_release(
                    ledger,
                    project,
                    other,
                    &identity.session,
                    "superseded_by_claim",
                    Some(&after_ids),
                )
                .map_err(|e| {
                    let earlier = if done.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "; the release of stale {} (superseded_by_claim) WAS written in this step",
                            done.join(", ")
                        )
                    };
                    LedgerError::Message(format!(
                        "the claim of {role_name} WAS written and holds; the release of stale {other} {}{earlier}; {}",
                        release_outcome(&e),
                        if matches!(e, LedgerError::OutcomeUnknown { .. }) {
                            "run `cort role who` first".to_string()
                        } else {
                            format!("run `cort role release {other} --session {}`", identity.session)
                        }
                    ))
                })?;
                done.push(other);
            }
            let mut out = json!({
                "outcome": "claimed",
                "role": role_name,
                "lease": lease_json(lease),
            });
            if let Some(takeover) = takeover {
                out["takeover"] = takeover;
            }
            Ok(out)
        }
        winner => {
            // #36's ungated write again: the withdrawal of the claim this command just wrote,
            // whichever race it lost.
            write_release(
                ledger,
                project,
                role_name,
                &identity.session,
                "lost_claim",
                None,
            )
            .map_err(|e| match winner {
                Some(_) => lost_claim_unreleased(event_id, role_name, &e),
                None => unreleased_claim(event_id, role_name, &identity.session, &e, false),
            })?;
            Err(match winner {
                Some(lease) => withdrawn(
                    if as_human == Some(role::AGENT_PROPOSAL) {
                        proposal_held_refusal(role_name, lease)
                    } else {
                        role_held(role_name, lease)
                    },
                    event_id,
                ),
                None => {
                    if as_human == Some(role::AGENT_PROPOSAL) {
                        withdrawn(
                            proposal_refused(
                                format!(
                                    "the re-read shows no lease for {role_name}; the agent-proposal claim did not take"
                                ),
                                json!({"role": role_name, "event": event_id}),
                            ),
                            event_id,
                        )
                    } else {
                        LedgerError::Message(format!(
                            "role event {} was written but the re-read shows no lease for {role_name}; run `cort role who` before re-running",
                            event_id
                        ))
                    }
                }
            })
        }
    }
}

pub fn release(
    root: &Path,
    role_name: &str,
    identity: &Identity,
    holder: Option<&str>,
    why: Option<String>,
    as_human: Option<&str>,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    release_with(
        root,
        role_name,
        identity,
        holder,
        why,
        as_human,
        harness,
        &Ledger::open()?,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn release_with(
    root: &Path,
    role_name: &str,
    identity: &Identity,
    holder: Option<&str>,
    why: Option<String>,
    as_human: Option<&str>,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    role::check_role_name(role_name)?;
    if let Some(why) = &why {
        role::validate_why(why)?;
    }
    let target = holder
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&identity.session)
        .to_string();
    role::validate_session(&target)?;
    // Releasing another session's lease needs §3's authority; one's own does not. An agent
    // proposal never has it (#19 §13.4), whatever lease its session holds — and the refusal
    // needs no read, so it precedes one.
    if target != identity.session && as_human == Some(role::AGENT_PROPOSAL) {
        return Err(LedgerError::Refused {
            code: "role_not_permitted",
            message: format!(
                "an agent proposal may not release {target}'s lease on {role_name}; releasing another session's lease is the human's or the coordinator's"
            ),
            detail: json!({"role": role_name, "holder": target}),
        });
    }
    let project = project(root)?;
    let (cast, _, ids) = load(ledger, &project).map_err(crate::remind_store::not_recorded)?;
    if target != identity.session {
        authority(&cast, &identity.session, as_human)?;
    }
    match held(&cast, role_name) {
        Some(lease) if lease.session == target && lease.state != LeaseState::Released => {}
        _ => {
            return Err(LedgerError::Refused {
                code: "role_not_held",
                message: format!(
                    "session {target} does not hold a lease on {role_name}; nothing was written"
                ),
                detail: json!({"role": role_name, "session": target}),
            })
        }
    }
    let mut event = new_event(
        RoleEventKind::Release,
        &format!("{role_name}\0{target}"),
        harness,
    )?;
    event.role = Some(role_name.to_string());
    event.session = Some(target.clone());
    event.why = why;
    if target != identity.session {
        event.by = Some(identity.session.clone());
    }
    if let Some(as_human) = as_human {
        event.as_human = Some(as_human.to_string());
    }
    write_event(ledger, &project, &event, Some(&ids))?;
    let mut out = json!({
        "outcome": "released",
        "role": role_name,
        "session": target,
        "event": event.id,
    });
    if let Some(why) = &event.why {
        out["event_why"] = json!(why);
    }
    Ok(out)
}

pub fn renew(
    root: &Path,
    identity: &Identity,
    harness: Option<String>,
) -> Result<Value, LedgerError> {
    renew_with(root, identity, harness, &Ledger::open()?)
}

/// A renew loop that already wrote some of its roles and then failed (#36 r2): the error must
/// name the renewals that landed, keep an uncertain outcome uncertain, and never let a plain
/// `NotRecorded`/`OutcomeUnknown` reach the CLI's "nothing was written" text. A refusal keeps
/// its code (wake matches `reference_moved`); the uncertain and the not-written cases become
/// messages that carry both halves.
fn partial_renew_error(renewed: &[String], error: LedgerError) -> LedgerError {
    if renewed.is_empty() {
        return error;
    }
    let landed = renewed.join(", ");
    match error {
        LedgerError::Refused {
            code,
            message,
            detail,
        } => LedgerError::Refused {
            code,
            message: format!("{message}; the renew of {landed} WAS written before this failure"),
            detail,
        },
        LedgerError::OutcomeUnknown { id, kind, .. } => LedgerError::Message(format!(
            "the renew of {landed} WAS written; the renew after it (event {id}) may or may not \
             have been written (outcome unknown, {kind:?}); run `cort role who` before re-running"
        )),
        other => LedgerError::Message(format!(
            "the renew of {landed} WAS written; the renew after it was not ({other:?}); \
             run `cort role renew` again"
        )),
    }
}

/// One renew event per role this session still holds — live, or stale because it sat idle past
/// `stale-after` with nobody taking over (it is still the holder, so the renew revives the
/// lease). A lease another session took over is never renewed. A session holding none is a
/// no-op.
pub fn renew_with(
    root: &Path,
    identity: &Identity,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    renew_with_ids(root, identity, harness, ledger, None)
}

/// #36 r2: `expected` is the component a caller read before deciding, as in
/// [`claim_with_ids`]; a renew whose own read sees different members refuses before writing.
pub(crate) fn renew_with_ids(
    root: &Path,
    identity: &Identity,
    harness: Option<String>,
    ledger: &Ledger,
    expected: Option<&[String]>,
) -> Result<Value, LedgerError> {
    let project = project(root)?;
    let (cast, _, ids) = load(ledger, &project).map_err(crate::remind_store::not_recorded)?;
    if let Some(moved) = component_moved(expected, &ids) {
        return Err(moved);
    }
    // Only roles this session is the holder of (live or stale): the fold ignores a renew by
    // anyone else, so writing one would only look like a heartbeat.
    let standing = cast.held_by(&identity.session);
    let mut renewed = Vec::new();
    for lease in standing {
        let mut event = new_event(
            RoleEventKind::Renew,
            &format!("{}\0{}", lease.role, identity.session),
            harness.clone(),
        )?;
        event.role = Some(lease.role.clone());
        event.session = Some(identity.session.clone());
        event.host = Some(identity.host.clone());
        event.model = identity.model.clone();
        event.account = Some(identity.account.clone());
        write_event(ledger, &project, &event, Some(&ids))
            .map_err(|error| partial_renew_error(&renewed, error))?;
        renewed.push(lease.role.clone());
    }
    if renewed.is_empty() {
        Ok(json!({"outcome": "noop"}))
    } else {
        Ok(json!({"outcome": "renewed", "roles": renewed}))
    }
}

/// One lean field, reminders' rule: control characters become spaces and an empty value prints
/// as `-`, because `read` collapses runs of tabs.
fn lean_field(s: &str) -> String {
    crate::remind_store::lean_field(s)
}

fn lean_session8(session: &str) -> String {
    lean_field(&session.chars().take(8).collect::<String>())
}

/// `-f lean` for `cort role <verb>`: one line per item, no field ever empty. `who` prints
/// `role session8 host model account live|stale last_seen drift`; `show` prints one line per
/// role (`role hosts session8 state`) or a `key value` card for one role.
pub fn render_lean(verb: &str, payload: &Value) -> String {
    let mut out = String::new();
    match verb {
        "define" => {
            out.push_str(&format!(
                "defined {}\n",
                lean_field(payload["definition"]["role"].as_str().unwrap_or(""))
            ));
        }
        "assign" | "unassign" => {
            out.push_str(&format!(
                "{} {} {}\n",
                lean_field(payload["outcome"].as_str().unwrap_or("")),
                lean_field(payload["role"].as_str().unwrap_or("")),
                lean_field(payload["host"].as_str().unwrap_or(""))
            ));
        }
        "claim" => {
            let mut line = format!(
                "claimed {}",
                lean_field(payload["role"].as_str().unwrap_or(""))
            );
            if let Some(previous) = payload["takeover"]["previous_holder"].as_str() {
                line.push_str(&format!(" takeover from {}", lean_session8(previous)));
            }
            line.push('\n');
            out.push_str(&line);
        }
        "release" => {
            out.push_str(&format!(
                "released {} {} {}\n",
                lean_field(payload["role"].as_str().unwrap_or("")),
                lean_session8(payload["session"].as_str().unwrap_or("")),
                lean_field(payload["event_why"].as_str().unwrap_or(""))
            ));
        }
        "renew" => {
            let roles: Vec<&str> = payload["roles"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            if roles.is_empty() {
                out.push_str("noop\n");
            } else {
                for role in roles {
                    out.push_str(&format!("renewed {}\n", lean_field(role)));
                }
            }
        }
        "who" => {
            for lease in payload["holders"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                let drift = lease["drift"]
                    .as_array()
                    .map(|d| {
                        d.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                out.push_str(&format!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                    lean_field(lease["role"].as_str().unwrap_or("")),
                    lean_session8(lease["session"].as_str().unwrap_or("")),
                    lean_field(lease["host"].as_str().unwrap_or("")),
                    lean_field(lease["model"].as_str().unwrap_or("")),
                    lean_field(lease["account"].as_str().unwrap_or("")),
                    lean_field(lease["state"].as_str().unwrap_or("")),
                    lean_field(lease["last_seen"].as_str().unwrap_or("")),
                    lean_field(&drift),
                ));
            }
        }
        "show" => {
            // #19 §13.3: a card or host an agent proposed carries ` (agent proposal)` beside it.
            let suffix = |value: &Value| {
                if value["as"].as_str() == Some(role::AGENT_PROPOSAL) {
                    " (agent proposal)"
                } else {
                    ""
                }
            };
            if let Some(roles) = payload["roles"].as_array() {
                for role in roles {
                    let lease = &role["lease"];
                    // Per-host provenance lives on the placements entries; assigned_hosts stays
                    // the pinned plain string array.
                    let hosts = payload["placements"]
                        .as_array()
                        .map(|placements| {
                            placements
                                .iter()
                                .filter(|p| p["role"] == role["role"])
                                .map(|p| {
                                    format!(
                                        "{}{}",
                                        lean_field(p["host"].as_str().unwrap_or("")),
                                        suffix(p)
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_else(|| {
                            role["assigned_hosts"]
                                .as_array()
                                .map(|hosts| {
                                    hosts
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .collect::<Vec<_>>()
                                        .join(",")
                                })
                                .unwrap_or_default()
                        });
                    out.push_str(&format!(
                        "{}{}\t{}\t{}\t{}\n",
                        lean_field(role["role"].as_str().unwrap_or("")),
                        suffix(role),
                        lean_field(&hosts),
                        lean_session8(lease["session"].as_str().unwrap_or("")),
                        lean_field(lease["state"].as_str().unwrap_or("")),
                    ));
                }
            } else {
                let role = &payload["role"];
                let mut lines = vec![format!(
                    "role\t{}{}",
                    lean_field(role["role"].as_str().unwrap_or("")),
                    suffix(role)
                )];
                if role.get("defined").is_some_and(Value::is_boolean) {
                    lines.push("defined\tfalse".to_string());
                } else {
                    for (key, label) in [
                        ("duties", "duties"),
                        ("keeps", "keeps"),
                        ("may", "may"),
                        ("must_not", "must_not"),
                        ("answers_to", "answers_to"),
                        ("if_coordinator_absent", "if_coordinator_absent"),
                        ("host_kind", "host_kind"),
                        ("quote", "quote"),
                        ("model", "model"),
                        ("account", "account"),
                    ] {
                        lines.push(format!(
                            "{label}\t{}",
                            lean_field(role[key].as_str().unwrap_or(""))
                        ));
                    }
                    lines.push(format!(
                        "deputy\t{}",
                        lean_field(if role["deputy"].as_bool().unwrap_or(false) {
                            "true"
                        } else {
                            "false"
                        })
                    ));
                    lines.push(format!(
                        "stale_after\t{}",
                        lean_field(&role["stale_after"].as_u64().unwrap_or(0).to_string())
                    ));
                    lines.push(format!(
                        "priority\t{}",
                        lean_field(&role["priority"].as_u64().unwrap_or(0).to_string())
                    ));
                }
                // #19 r2: per-host provenance rides the `placements` entries (as in the list
                // form), so an agent-proposal host is marked here too; a payload without
                // `placements` falls back to the plain `assigned_hosts` array.
                let assigned = payload["placements"].as_array().map_or_else(
                    || {
                        role["assigned_hosts"]
                            .as_array()
                            .map(|hosts| {
                                hosts
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(",")
                            })
                            .unwrap_or_default()
                    },
                    |placements| {
                        placements
                            .iter()
                            .filter(|p| p["role"] == role["role"])
                            .map(|p| {
                                format!(
                                    "{}{}",
                                    lean_field(p["host"].as_str().unwrap_or("")),
                                    suffix(p)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(",")
                    },
                );
                lines.push(format!("assigned\t{}", lean_field(&assigned)));
                if let Some(lease) = role.get("lease") {
                    lines.push(format!(
                        "lease_session\t{}",
                        lean_session8(lease["session"].as_str().unwrap_or(""))
                    ));
                    lines.push(format!(
                        "lease_state\t{}",
                        lean_field(lease["state"].as_str().unwrap_or(""))
                    ));
                    lines.push(format!(
                        "lease_last_seen\t{}",
                        lean_field(lease["last_seen"].as_str().unwrap_or(""))
                    ));
                }
                out.push_str(&format!("{}\n", lines.join("\n")));
            }
        }
        _ => out.push_str(&format!(
            "{}\n",
            lean_field(payload["outcome"].as_str().unwrap_or(""))
        )),
    }
    out
}
