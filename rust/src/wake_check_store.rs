//! Storage for `cort wake check`: append-only check events in the ledger's Turso database.
//! Reads cover the project's alias component; writes go under the current project id and use
//! the ledger's checked-write rule (insert by id, read the id back when the response is lost).
//! Trust and probe running live in [`crate::probe`]; this module only reads, writes and folds.

use crate::memory_store::{
    execute_provisioned, outcome_unknown, pipeline_provisioned, project, Ledger, LedgerError,
    COMPONENT,
};
use crate::probe::{ProbeOutcome, ProbeResult, ProbeSpec, Trust, TrustError};
use crate::remote::{Cell, Stmt};
use crate::wake_check::{self, Check, EventKind, Folded, WakeCheckEvent};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

const INSERT: &str =
    "INSERT OR IGNORE INTO project_wake_checks (project, id, body) VALUES (?, ?, ?)";
const FIND: &str = "SELECT 1 FROM project_wake_checks WHERE project = ? AND id = ?";
const EVENTS_REPORTED_ABOVE: usize = 2000;

pub struct AddArgs {
    pub name: String,
    pub probe: String,
    pub expect: Option<String>,
    pub if_missing: Option<String>,
    pub role: Option<String>,
    pub harness: Option<String>,
}

pub(crate) fn read_stmt(project: &str) -> Stmt {
    let sql =
        format!("SELECT project, body FROM project_wake_checks WHERE project IN ({COMPONENT})");
    Stmt::new(sql, vec![Cell::Text(project.into())])
}

pub(crate) fn parse_rows(rows: &[Vec<Cell>]) -> Result<Vec<WakeCheckEvent>, LedgerError> {
    let mut events = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(Cell::Text(body)) = row.get(1) else {
            return Err(LedgerError::Message("invalid remote wake check row".into()));
        };
        let event = wake_check::parse_event(body)
            .map_err(|e| LedgerError::Message(format!("invalid remote wake check row: {e}")))?;
        events.push(event);
    }
    Ok(events)
}

/// Every wake-check event of the component. The read carries no `CREATE`: when the server
/// reports a table missing the tables are created and the read repeated, so a fresh
/// database answers with no events rather than an error.
pub fn read_events_with(
    ledger: &Ledger,
    project: &str,
) -> Result<Vec<WakeCheckEvent>, LedgerError> {
    let results = pipeline_provisioned(ledger.db(), &[read_stmt(project)])
        .map_err(|e| LedgerError::Remote(e.kind))?;
    let rows = &results
        .first()
        .ok_or_else(|| LedgerError::Message("missing remote wake check result".into()))?
        .rows;
    parse_rows(rows)
}

/// The events and the fold, in one read.
fn load(ledger: &Ledger, project: &str) -> Result<(Vec<WakeCheckEvent>, Folded), LedgerError> {
    let events = read_events_with(ledger, project)?;
    let folded = wake_check::fold(events.clone());
    Ok((events, folded))
}

/// The local trust list, and the report line when its file is invalid (read as empty).
fn load_trust() -> (Trust, Option<String>) {
    match Trust::load(&crate::data_dir::data_dir()) {
        Ok(trust) => (trust, None),
        Err(TrustError::Invalid(message)) => (Trust::empty(), Some(message)),
    }
}

fn new_event(
    kind: EventKind,
    seed: &str,
    harness: Option<String>,
) -> Result<WakeCheckEvent, LedgerError> {
    let timestamp = crate::remind_store::now_ns()?;
    let machine = crate::usage::machine_id();
    let digest = crate::memory::hash(
        format!(
            "{}\0{seed}\0{machine}\0{timestamp}",
            wake_check::kind_name(kind)
        )
        .as_bytes(),
    );
    Ok(WakeCheckEvent {
        id: digest[..16].to_string(),
        kind,
        check: None,
        probe: None,
        expect: None,
        if_missing: None,
        role: None,
        recorded_at: timestamp.to_string(),
        recorded_machine: Some(machine.to_string()),
        recorded_machine_source: Some(crate::usage::machine_id_source().to_string()),
        harness,
    })
}

/// Insert one event by id. A lost response is settled by reading the id back: found means it
/// landed, absent means it did not, and an unreadable answer is `OutcomeUnknown` with the id.
fn write_event(ledger: &Ledger, project: &str, event: &WakeCheckEvent) -> Result<(), LedgerError> {
    let body = serde_json::to_string(event).map_err(|e| LedgerError::Message(e.to_string()))?;
    let args = vec![
        Cell::Text(project.into()),
        Cell::Text(event.id.clone()),
        Cell::Text(body),
    ];
    match execute_provisioned(ledger.db(), INSERT, args) {
        Ok(result) if result.affected_row_count == 1 => Ok(()),
        Ok(result) if result.affected_row_count == 0 => Err(LedgerError::Message(format!(
            "wake check event {} already exists; nothing was written",
            event.id
        ))),
        Ok(_) => Err(LedgerError::Message(
            "insert affected more than one row".into(),
        )),
        Err(error) if outcome_unknown(error.kind) => match ledger.db().execute(
            FIND,
            vec![Cell::Text(project.into()), Cell::Text(event.id.clone())],
        ) {
            Ok(found) if !found.rows.is_empty() => Ok(()),
            Ok(_) => Err(LedgerError::NotRecorded { kind: error.kind }),
            Err(_) => Err(LedgerError::OutcomeUnknown {
                id: event.id.clone(),
                key: None,
                kind: error.kind,
            }),
        },
        Err(error) => Err(LedgerError::NotRecorded { kind: error.kind }),
    }
}

/// One check as `list` shows it: the fields, the probe's sha8 and whether this machine
/// trusts that hash.
fn check_json(c: &Check, trusted: bool) -> Value {
    let mut value = json!({
        "name": c.name,
        "probe": c.probe,
        "sha8": Trust::sha8(&c.probe),
        "trusted": trusted,
        "last_activity": c.last_activity,
    });
    if let Some(expect) = &c.expect {
        value["expect"] = json!(expect);
    }
    if let Some(if_missing) = &c.if_missing {
        value["if_missing"] = json!(if_missing);
    }
    if let Some(role) = &c.role {
        value["role"] = json!(role);
    }
    value
}

/// The fold with `written` added, as the reply after a confirmed write.
fn after_write(events: &[WakeCheckEvent], written: WakeCheckEvent) -> Folded {
    let mut all = events.to_vec();
    all.push(written);
    wake_check::fold(all)
}

fn find<'a>(folded: &'a Folded, name: &str) -> Option<&'a Check> {
    folded.checks.iter().find(|c| c.name == name)
}

/// A read before a write: a failure there means nothing was written.
fn not_recorded(error: LedgerError) -> LedgerError {
    crate::remind_store::not_recorded(error)
}

pub fn add(root: &Path, args: AddArgs) -> Result<Value, LedgerError> {
    add_with(root, args, &Ledger::open()?)
}

pub fn add_with(root: &Path, args: AddArgs, ledger: &Ledger) -> Result<Value, LedgerError> {
    // Re-validated here (the CLI refuses before opening the ledger; direct callers get the
    // same refusal before any read).
    wake_check::validate_add(
        &args.name,
        &args.probe,
        args.expect.as_deref(),
        args.if_missing.as_deref(),
        args.role.as_deref(),
    )?;
    let project = project(root)?;
    let (events, _) = load(ledger, &project).map_err(not_recorded)?;
    let mut event = new_event(
        EventKind::Add,
        &format!("{}\0{}", args.name, args.probe),
        args.harness,
    )?;
    event.check = Some(args.name.clone());
    event.probe = Some(args.probe.clone());
    event.expect = args.expect.clone();
    event.if_missing = args.if_missing.clone();
    event.role = args.role.clone();
    write_event(ledger, &project, &event)?;
    let (trust, _) = load_trust();
    let folded = after_write(&events, event);
    let check = find(&folded, &args.name);
    Ok(json!({
        "outcome": "added",
        "check": check.map(|c| check_json(c, trust.is_trusted(&c.probe))),
    }))
}

pub fn remove(root: &Path, name: &str, harness: Option<String>) -> Result<Value, LedgerError> {
    remove_with(root, name, harness, &Ledger::open()?)
}

pub fn remove_with(
    root: &Path,
    name: &str,
    harness: Option<String>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    if !wake_check::valid_name(name) {
        return Err(format!(
            "wake_check_name_invalid: {name:?} must match [a-z0-9][a-z0-9-]{{0,39}}"
        )
        .into());
    }
    let project = project(root)?;
    let (_, folded) = load(ledger, &project).map_err(not_recorded)?;
    if find(&folded, name).is_none() {
        return Err(LedgerError::Message(format!(
            "wake_check_not_found: {name} is not an active check"
        )));
    }
    let mut event = new_event(EventKind::Remove, name, harness)?;
    event.check = Some(name.to_string());
    write_event(ledger, &project, &event)?;
    Ok(json!({"outcome": "removed", "name": name}))
}

pub fn list(root: &Path, role: Option<&str>) -> Result<Value, LedgerError> {
    list_with(root, role, &Ledger::open()?)
}

/// The active checks in name order, each with its probe's sha8 and `trusted` on this
/// machine; `--role` keeps only the checks carrying that role.
pub fn list_with(root: &Path, role: Option<&str>, ledger: &Ledger) -> Result<Value, LedgerError> {
    let project = project(root)?;
    let (events, folded) = load(ledger, &project)?;
    let (trust, trust_file_invalid) = load_trust();
    let checks: Vec<Value> = folded
        .checks
        .iter()
        .filter(|c| role.is_none_or(|r| c.role.as_deref() == Some(r)))
        .map(|c| check_json(c, trust.is_trusted(&c.probe)))
        .collect();
    let mut out = json!({
        "project_id": project,
        "checks": checks,
    });
    if !folded.orphan_events.is_empty() {
        out["orphan_events"] = serde_json::to_value(&folded.orphan_events)
            .map_err(|e| LedgerError::Message(e.to_string()))?;
    }
    if events.len() > EVENTS_REPORTED_ABOVE {
        out["events_total"] = json!(events.len());
    }
    if let Some(message) = trust_file_invalid {
        out["trust_file_invalid"] = json!(message);
    }
    Ok(out)
}

/// Resolve a hash prefix against the listed hashes: at least 8 hex characters, exactly one
/// hit. The refusal words are wake's own (`wake_trust_prefix_invalid`,
/// `wake_trust_not_found`, `wake_trust_ambiguous`).
fn resolve_trust_prefix<'a>(
    hashes: impl Iterator<Item = &'a str>,
    prefix: &str,
) -> Result<String, String> {
    let hex = prefix
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if prefix.len() < 8 || !hex {
        return Err(format!(
            "wake_trust_prefix_invalid: {prefix:?} needs at least 8 hex characters"
        ));
    }
    let mut hits: Vec<&str> = hashes.filter(|h| h.starts_with(prefix)).collect();
    hits.sort_unstable();
    hits.dedup();
    match hits.as_slice() {
        [] => Err(format!(
            "wake_trust_not_found: {prefix} matches no listed probe hash"
        )),
        [one] => Ok((*one).to_string()),
        _ => Err(format!(
            "wake_trust_ambiguous: {prefix} matches several listed probe hashes"
        )),
    }
}

pub fn trust(root: &Path, prefix: Option<&str>) -> Result<Value, LedgerError> {
    trust_with(root, prefix, &Ledger::open()?)
}

/// Record trust locally: `None` trusts every listed hash (`all-listed`), a prefix the one
/// listed hash it resolves to. Existing entries are kept -- trusting one more never revokes
/// another -- and the file is replaced atomically. The reply names exactly what was newly
/// trusted (`added`, with each check's name, sha8 and full probe text) beside what already
/// was (`already`): an operator must never have to guess what a trust command just allowed
/// this machine to run. An unreadable or malformed existing file is never overwritten: the
/// command refuses with `wake_trust_file_invalid` and a human repairs the file.
pub fn trust_with(
    root: &Path,
    prefix: Option<&str>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    let project = project(root)?;
    let (_, folded) = load(ledger, &project).map_err(not_recorded)?;
    // hash -> (name, probe): the first check by name that carries the command.
    let mut by_hash: std::collections::BTreeMap<String, (&str, &str)> =
        std::collections::BTreeMap::new();
    for c in &folded.checks {
        by_hash
            .entry(Trust::hash(&c.probe))
            .or_insert((&c.name, &c.probe));
    }
    let listed: BTreeSet<String> = by_hash.keys().cloned().collect();
    let added: BTreeSet<String> = match prefix {
        None => listed.clone(),
        Some(prefix) => {
            let one = resolve_trust_prefix(listed.iter().map(String::as_str), prefix)
                .map_err(LedgerError::Message)?;
            BTreeSet::from([one])
        }
    };
    let dir = crate::data_dir::data_dir();
    let _lock = take_trust_lock(&dir)?;
    // An invalid existing file is a refusal, not a silent replacement: its bytes survive
    // for a human to repair, and nothing is written.
    let existing = match Trust::load(&dir) {
        Ok(trust) => trust.into_commands(),
        Err(TrustError::Invalid(reason)) => {
            return Err(LedgerError::Message(format!(
                "wake_trust_file_invalid: {}: {reason}",
                Trust::path(&dir).display()
            )));
        }
    };
    // `added` is what this command newly trusts (name, sha8 and the full probe text),
    // in check-name order like the list; `already` is what the file held among the
    // listed hashes.
    let mut commands = existing.clone();
    let mut added: Vec<Value> = added
        .iter()
        .filter(|hash| commands.insert(hash.to_string()))
        .map(|hash| {
            let (name, probe) = by_hash.get(hash).copied().unwrap_or(("", ""));
            json!({
                "name": name,
                "sha8": hash.chars().take(8).collect::<String>(),
                "probe": probe,
            })
        })
        .collect();
    added.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    let already: Vec<String> = existing
        .intersection(&listed)
        .map(|hash| hash.chars().take(8).collect::<String>())
        .collect();
    let path = Trust::path(&dir);
    Trust::write(&dir, &commands).map_err(LedgerError::Message)?;
    Ok(json!({
        "outcome": "trusted",
        "count": commands.len(),
        "added": added,
        "already": already,
        "path": path,
    }))
}

/// Hold an exclusive flock on `wake-trust.lock` beside the trust file, so two concurrent
/// `cort wake trust` commands serialize their load-extend-write instead of losing one
/// another's entries. The same minimal-FFI lock `upgrade.rs` already exposes; a holder that
/// lingers past a short retry is reported, never waited on forever.
fn take_trust_lock(dir: &Path) -> Result<std::fs::File, LedgerError> {
    use crate::upgrade::LockError;
    std::fs::create_dir_all(dir).map_err(|e| {
        LedgerError::Message(format!(
            "wake_trust_lock_unavailable: {}: {e}",
            dir.display()
        ))
    })?;
    let path = dir.join("wake-trust.lock");
    for _ in 0..20 {
        match crate::upgrade::try_exclusive_lock(&path) {
            Ok(file) => return Ok(file),
            Err(LockError::AdmissionBusy) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => {
                return Err(LedgerError::Message(format!(
                    "wake_trust_lock_unavailable: {}",
                    path.display()
                )));
            }
        }
    }
    Err(LedgerError::Message(
        "wake_trust_lock_busy: another cort wake trust is running".into(),
    ))
}

pub fn run_checks(root: &Path, role: Option<&str>) -> Result<Value, LedgerError> {
    run_checks_with(root, role, &Ledger::open()?)
}

/// Test seam: the shell the probes run through is injectable, so a spawn failure can be
/// exercised end to end. Nothing outside the tests passes anything but `sh`.
#[doc(hidden)]
pub fn run_checks_with_shell(
    root: &Path,
    role: Option<&str>,
    ledger: &Ledger,
    shell: &str,
) -> Result<Value, LedgerError> {
    run_checks_in(root, role, ledger, shell)
}

/// Run the (role-filtered) checks now, trusted ones only, and report each outcome. For a
/// human or an agent to test a probe; the same runner the wake brief will use.
pub fn run_checks_with(
    root: &Path,
    role: Option<&str>,
    ledger: &Ledger,
) -> Result<Value, LedgerError> {
    run_checks_in(root, role, ledger, "sh")
}

fn run_checks_in(
    root: &Path,
    role: Option<&str>,
    ledger: &Ledger,
    shell: &str,
) -> Result<Value, LedgerError> {
    let project = project(root)?;
    let (_, folded) = load(ledger, &project)?;
    let (trust, trust_file_invalid) = load_trust();
    let specs: Vec<ProbeSpec> = folded
        .checks
        .iter()
        .filter(|c| role.is_none_or(|r| c.role.as_deref() == Some(r)))
        .map(|c| ProbeSpec {
            name: c.name.clone(),
            cmd: c.probe.clone(),
            expect: c.expect.clone(),
        })
        .collect();
    let results: Vec<ProbeResult> = crate::probe::run_probes_with_shell(
        root,
        &specs,
        &trust,
        crate::probe::PER_PROBE,
        crate::probe::TOTAL,
        shell,
    );
    let count = |wanted: ProbeOutcome| results.iter().filter(|r| r.outcome == wanted).count();
    let rows: Vec<Value> = results
        .iter()
        .map(|r| {
            let mut value = serde_json::to_value(r).unwrap_or(Value::Null);
            // `if_missing` tells the operator what to do about a check that ran and is
            // not ok; an `error` (cort could not even start the probe) is not that.
            let wants_text = !matches!(r.outcome, ProbeOutcome::Ok | ProbeOutcome::Error);
            if let (true, Some(check)) =
                (wants_text, folded.checks.iter().find(|c| c.name == r.name))
            {
                if let Some(if_missing) = &check.if_missing {
                    value["if_missing"] = json!(if_missing);
                }
            }
            value
        })
        .collect();
    let mut out = json!({
        "outcome": "ran",
        "project_id": project,
        "results": rows,
        "ok": count(ProbeOutcome::Ok),
        "missing": count(ProbeOutcome::Missing),
        "timeout": count(ProbeOutcome::Timeout),
        "untrusted": count(ProbeOutcome::Untrusted),
        "skipped": count(ProbeOutcome::Skipped),
        "error": count(ProbeOutcome::Error),
        "per_probe_ms": crate::probe::PER_PROBE.as_millis(),
        "total_ms": crate::probe::TOTAL.as_millis(),
    });
    if let Some(message) = trust_file_invalid {
        out["trust_file_invalid"] = json!(message);
    }
    Ok(out)
}

/// One lean field: control characters become spaces and an empty value prints as `-`,
/// because `read` collapses runs of tabs.
fn lean_field(s: &str) -> String {
    crate::remind_store::lean_field(s)
}

/// `-f lean` for `cort wake <verb>`: `check add` prints `added <name>`; `check remove`
/// prints `removed <name>`; `check list` one TSV row per check
/// (`<name> <sha8> <trusted|untrusted> <probe> <role|->`); `trust` prints `trusted <n>`;
/// `run-checks` one TSV row per result (`<name> <outcome> <exit|-> <if_missing|->`).
/// No field is ever empty.
pub fn render_lean(verb: &str, payload: &Value) -> String {
    let mut out = String::new();
    match verb {
        "check-add" => {
            out.push_str(&format!(
                "added {}\n",
                lean_field(payload["check"]["name"].as_str().unwrap_or(""))
            ));
        }
        "check-remove" => {
            out.push_str(&format!(
                "removed {}\n",
                lean_field(payload["name"].as_str().unwrap_or(""))
            ));
        }
        "check-list" => {
            if let Some(message) = payload["trust_file_invalid"].as_str() {
                out.push_str(&format!("trust_file_invalid\t{}\n", lean_field(message)));
            }
            for c in payload["checks"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                out.push_str(&format!(
                    "{}\t{}\t{}\t{}\t{}\n",
                    lean_field(c["name"].as_str().unwrap_or("")),
                    lean_field(c["sha8"].as_str().unwrap_or("")),
                    if c["trusted"].as_bool().unwrap_or(false) {
                        "trusted"
                    } else {
                        "untrusted"
                    },
                    serde_json::to_string(c["probe"].as_str().unwrap_or("")).unwrap_or_default(),
                    lean_field(c["role"].as_str().unwrap_or("")),
                ));
            }
        }
        "trust" => {
            out.push_str(&format!(
                "trusted {}\n",
                payload["count"].as_u64().unwrap_or(0)
            ));
            for added in payload["added"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                out.push_str(&format!(
                    "added\t{}\t{}\t{}\n",
                    lean_field(added["name"].as_str().unwrap_or("")),
                    lean_field(added["sha8"].as_str().unwrap_or("")),
                    serde_json::to_string(added["probe"].as_str().unwrap_or(""))
                        .unwrap_or_default(),
                ));
            }
            for already in payload["already"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                out.push_str(&format!(
                    "already\t{}\n",
                    lean_field(already.as_str().unwrap_or(""))
                ));
            }
        }
        "run-checks" => {
            if let Some(message) = payload["trust_file_invalid"].as_str() {
                out.push_str(&format!("trust_file_invalid\t{}\n", lean_field(message)));
            }
            for r in payload["results"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                out.push_str(&format!(
                    "{}\t{}\t{}\t{}\n",
                    lean_field(r["name"].as_str().unwrap_or("")),
                    lean_field(r["outcome"].as_str().unwrap_or("")),
                    r["exit_code"]
                        .as_i64()
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    lean_field(r["if_missing"].as_str().unwrap_or("")),
                ));
                if let Some(reason) = r["reason"].as_str() {
                    out.push_str(&format!(
                        "error_reason\t{}\t{}\n",
                        lean_field(r["name"].as_str().unwrap_or("")),
                        lean_field(reason)
                    ));
                }
            }
        }
        "brief" => {
            let brief = payload["brief"].as_str().unwrap_or("");
            out.push_str(brief);
            if !brief.ends_with('\n') {
                out.push('\n');
            }
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::resolve_trust_prefix;

    #[test]
    fn lean_trust_preserves_control_characters_in_probe() {
        let probe = "printf 'one\ntwo\tthree'";
        let value = serde_json::json!({"count": 1, "added": [{"name": "x", "sha8": "12345678", "probe": probe}], "already": []});
        let output = super::render_lean("trust", &value);
        let field = output.lines().nth(1).unwrap().split('\t').nth(3).unwrap();
        assert_eq!(serde_json::from_str::<String>(field).unwrap(), probe);
    }

    /// `cort wake -f lean` success: the brief text itself, ending in exactly one newline.
    #[test]
    fn lean_brief_prints_the_text_with_one_trailing_newline() {
        let bare = serde_json::json!({"brief": "cort wake\nrole: dev"});
        assert_eq!(super::render_lean("brief", &bare), "cort wake\nrole: dev\n");
        let ended = serde_json::json!({"brief": "cort wake\nrole: dev\n"});
        assert_eq!(
            super::render_lean("brief", &ended),
            "cort wake\nrole: dev\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn trust_lock_serializes_access_and_creates_directory() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("new");
        let guard = super::take_trust_lock(&nested).unwrap();
        let path = nested.join("wake-trust.lock");
        assert!(matches!(
            crate::upgrade::try_exclusive_lock(&path),
            Err(crate::upgrade::LockError::AdmissionBusy)
        ));
        drop(guard);
        assert!(crate::upgrade::try_exclusive_lock(&path).is_ok());
    }

    /// Synthetic hashes: the resolution is pure, so the ambiguity, not-found and shape
    /// refusals are checked without going near the network or the fold.
    #[test]
    fn trust_prefix_resolution_over_synthetic_hashes() {
        let a = "aaaaaaaa111111111111111111111111111111111111111111111111111111aa";
        let a2 = "aaaaaaaa222222222222222222222222222222222222222222222222222222aa";
        let b = "bbbbbbbb333333333333333333333333333333333333333333333333333333bb";
        let hashes = [a, a2, b];
        // A prefix naming exactly one hash resolves to the whole hash.
        assert_eq!(resolve_trust_prefix(hashes.iter().copied(), b).unwrap(), b);
        assert_eq!(
            resolve_trust_prefix(hashes.iter().copied(), &b[..8]).unwrap(),
            b
        );
        // A prefix two listed hashes share is ambiguous, naming neither.
        let err = resolve_trust_prefix(hashes.iter().copied(), "aaaaaaaa").unwrap_err();
        assert!(err.starts_with("wake_trust_ambiguous"), "{err}");
        // A hex prefix naming nothing listed is not_found.
        let err = resolve_trust_prefix(hashes.iter().copied(), "cccccccc1").unwrap_err();
        assert!(err.starts_with("wake_trust_not_found"), "{err}");
        // Too short or not hex is a shape refusal.
        for bad in ["abc", "1234567z", "nothex00"] {
            let err = resolve_trust_prefix(hashes.iter().copied(), bad).unwrap_err();
            assert!(err.starts_with("wake_trust_prefix_invalid"), "{bad}: {err}");
        }
    }
}
