//! Reads for `cort role who` and `cort role show`: the append-only role events left in the
//! ledger's Turso database, over the project's alias component. Nothing here writes: the role
//! write verbs were switched off (claude-code #11407 step 4) and the old rows stay as they are.

use crate::memory_store::{pipeline_provisioned, project, Ledger, LedgerError, COMPONENT_CTE};
use crate::remote::{Cell, Stmt};
use crate::role::{self, Cast, Lease, LeaseState, RoleEvent};
use serde_json::{json, Value};
use std::path::Path;

/// The component's role events: the recursive component LEFT JOINs `project_roles`. A member
/// without events appears with a NULL body.
pub(crate) fn read_stmt(project: &str) -> Stmt {
    let sql = format!(
        "WITH RECURSIVE {COMPONENT_CTE} SELECT proj.p, r.body FROM proj \
         LEFT JOIN project_roles r ON r.project = proj.p"
    );
    Stmt::new(sql, vec![Cell::Text(project.into())])
}

pub(crate) fn parse_rows(rows: &[Vec<Cell>]) -> Result<Vec<RoleEvent>, LedgerError> {
    let mut events = Vec::with_capacity(rows.len());
    for row in rows {
        if !matches!(row.first(), Some(Cell::Text(_))) {
            return Err(LedgerError::Message("invalid remote component row".into()));
        }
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

/// Every project whose role events or folded leases name `session` (#28): one
/// full-table read of `project_roles`, grouped client-side by project, each
/// component folded on its own. A component that does not decode is isolated and
/// counted, never aborting the read. Read-only.
pub fn session_matches(
    ledger: &Ledger,
    session: &str,
) -> Result<(Vec<String>, usize), LedgerError> {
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
        matches.push(project);
    }
    Ok((matches, unreadable))
}

fn load(ledger: &Ledger, project: &str) -> Result<Cast, LedgerError> {
    let events = read_events_with(ledger, project)?;
    Ok(role::fold(events, crate::remind_store::now_ns()?))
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
    let cast = load(ledger, &project)?;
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
    let cast = load(ledger, &project)?;
    let holders: Vec<Value> = cast
        .leases
        .values()
        .filter(|l| l.state != LeaseState::Released)
        .map(lease_json)
        .collect();
    Ok(json!({"project_id": project, "holders": holders}))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_without_a_project_id_is_refused_even_with_no_event() {
        let ok = vec![Cell::Text("p".into()), Cell::Null];
        assert_eq!(parse_rows(std::slice::from_ref(&ok)).unwrap(), Vec::new());
        let error = parse_rows(&[ok, vec![Cell::Null, Cell::Null]]).unwrap_err();
        assert!(
            matches!(&error, LedgerError::Message(m) if m == "invalid remote component row"),
            "{error:?}"
        );
    }
}
