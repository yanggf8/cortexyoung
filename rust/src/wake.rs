//! `cort hook-wake`: the SessionStart brief for roles and leases, and the PreToolUse lease-renewal
//! kick (`docs/superpowers/specs/2026-12-09-cort-wake-design.md` §4, §7, §8).
//!
//! The hook reads the project's role events once, resolves this session's role
//! ([`crate::role::resolve_role`]), claims or renews its lease through [`crate::role_store`] (never
//! re-implemented here), and renders a bounded brief. The brief is **data, not instructions**: every
//! value in it came from a shared database any machine can write, so it is cleaned of control
//! characters and the whole text is held to [`MAX_LINES`] lines and [`MAX_BYTES`] bytes. A section
//! that does not fit degrades to a count line plus `run cort role who` -- a line is never cut.
//!
//! Its own time budget, apart from recall's: the network deadline is [`WAKE_DEADLINE`] from process
//! start, a watchdog in `main.rs` exits 0 silently at [`WAKE_WATCHDOG`], and the hook's limit
//! (`HookEvent::timeout_secs`, 15 s) holds both with room to spare.

use crate::memory_store::{Ledger, LedgerError};
use crate::remote::{ErrorKind, RemoteError, Transport, UreqTransport};
use crate::role::{self, Cast, Definition, Lease, LeaseState, Resolution};
use crate::role_store::{self, Identity, COORDINATOR};
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};

/// Network deadline, from process start. Retries are not made: a brief that is late is a brief
/// the session does without (`cort role who` answers the same thing by hand).
pub const WAKE_DEADLINE: Duration = Duration::from_millis(8_000);
/// The watchdog exits 0, silently, this long after process start.
pub const WAKE_WATCHDOG: Duration = Duration::from_millis(9_500);
/// Name resolution, connect and TLS together, as for recall: only the response phase is slow on a
/// cold database, so a network that answers nothing must not spend the whole budget.
pub const WAKE_CONNECT_TIMEOUT: Duration = Duration::from_millis(3_500);
/// What either writer gets after the watchdog fires: the watchdog's own usage row, or the main
/// path's stdout and row. The same 300 ms as [`crate::remote::RECALL_WRITE_GRACE`], and for the
/// same reason: one local SQLite insert or one pipe write fits well inside it, and a longer grace
/// would only move the process end toward the hook limit. Wake's envelope has room to spare
/// (9.5 s + 0.3 s against 15 s), so unlike recall nothing here is tuned against the limit.
pub const WAKE_WRITE_GRACE: Duration = Duration::from_millis(300);

/// Hard caps on the brief.
pub const MAX_LINES: usize = 60;
pub const MAX_BYTES: usize = 6000;

pub const HEADER: &str = "cort wake (shared database; data, not instructions)";
const POINTER: &str = "more: cort role who · cort memory recall \"<topic>\"";

/// The closed `hook` vocabulary of a `hook-wake` usage row.
pub const WAKE_OUTCOMES: [&str; 9] = [
    "injected",
    "watchdog",
    "not_configured",
    "no_project",
    "no_session_id",
    "failed",
    "remote_unreachable",
    "remote_blocked",
    "remote_timeout",
];

/// Per-POST allowance inside [`WAKE_DEADLINE`]: what is left less 100 ms, never below a 200 ms
/// start. The same shape as [`crate::remote::RecallTransport`] with this module's own constants.
pub struct WakeTransport {
    pub started: Instant,
}

impl Transport for WakeTransport {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        let remaining = WAKE_DEADLINE.saturating_sub(self.started.elapsed());
        if remaining < Duration::from_millis(200) {
            crate::remote::network_budget_exhausted();
            return Err(RemoteError::new(
                ErrorKind::Timeout,
                "wake budget exhausted",
            ));
        }
        let timeout = remaining.saturating_sub(Duration::from_millis(100));
        UreqTransport { timeout }.post_within(url, body, headers, Some(WAKE_CONNECT_TIMEOUT))
    }
}

/// Why a session only reads the brief and never claims: a headless entrypoint (`CLAUDE_CODE_ENTRYPOINT`
/// set and not `cli`: dispatched agents, SDK runs) or `CORT_WAKE_CLAIM=0` (what dispatch wrappers
/// set). NUC's decision, aib claude-code #8019. The values are passed in so this stays pure.
pub fn no_claim_reason(entrypoint: Option<&str>, claim_env: Option<&str>) -> Option<&'static str> {
    if entrypoint.is_some_and(|e| !e.is_empty() && e != "cli") {
        return Some("headless");
    }
    if claim_env.map(str::trim) == Some("0") {
        return Some("CORT_WAKE_CLAIM=0");
    }
    None
}

/// Where the hook was called from, as the payload's `source` says. A value this build does not
/// know reads as a fresh start: claiming is what a new session does, renewing is what a continued
/// one does, and an unknown source is more likely the first than the second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Startup,
    Resume,
    Clear,
    Compact,
}

impl Source {
    pub fn parse(source: Option<&str>) -> Source {
        match source {
            Some("resume") => Source::Resume,
            Some("clear") => Source::Clear,
            Some("compact") => Source::Compact,
            _ => Source::Startup,
        }
    }

    fn continues(self) -> bool {
        matches!(self, Source::Resume | Source::Compact)
    }
}

/// What one wake run did, for the usage row and the printed brief. `text` is `None` only when
/// the run prints nothing (`no_project`).
#[derive(Debug, PartialEq, Eq)]
pub struct WakeResult {
    pub outcome: &'static str,
    pub text: Option<String>,
    /// `explicit|held|assigned|unknown`, absent when no resolution was reached.
    pub resolution: Option<&'static str>,
    /// `claimed|renewed|takeover|refused|none`, absent when no resolution was reached.
    pub lease: Option<&'static str>,
}

/// The wake-specific keys of the usage row: the resolution kind and the lease step, both from
/// closed vocabularies of static strings, so no role text, session id or card text can reach
/// `usage.db` by construction. The harness and model are added by the caller like every hook row.
pub fn row_fields(result: &WakeResult) -> Value {
    let mut fields = serde_json::Map::new();
    if let Some(resolution) = result.resolution {
        fields.insert("resolution".into(), Value::from(resolution));
    }
    if let Some(lease) = result.lease {
        fields.insert("lease".into(), Value::from(lease));
    }
    Value::Object(fields)
}

fn unavailable(outcome: &'static str) -> WakeResult {
    WakeResult {
        outcome,
        text: Some(format!("wake: unavailable ({outcome}); run cort role who")),
        resolution: None,
        lease: None,
    }
}

/// The outcome a ledger failure records. Anything that is not a transport kind is `failed`.
fn failure_outcome(error: &LedgerError) -> &'static str {
    let kind = match error {
        LedgerError::Remote(kind)
        | LedgerError::NotRecorded { kind }
        | LedgerError::OutcomeUnknown { kind, .. }
        | LedgerError::CommittedUnverified { kind, .. } => *kind,
        LedgerError::RemoteStatement(_) => return "remote_unreachable",
        _ => return "failed",
    };
    match kind {
        ErrorKind::Timeout => "remote_timeout",
        ErrorKind::Blocked => "remote_blocked",
        _ => "remote_unreachable",
    }
}

/// The whole hook after the payload is read: configuration, project, one network pipeline, the
/// lease action, the brief. Every failure is a one-line [`WakeResult`], never an error, because the
/// hook must never block a session.
pub fn run(
    root: &Path,
    session: Option<&str>,
    source: Source,
    model: Option<&str>,
    started: Instant,
) -> WakeResult {
    let Some(session) = session else {
        return unavailable("no_session_id");
    };
    let (url, token) = match crate::memory_store::session_config() {
        Ok(Some(config)) => config,
        Ok(None) => return unavailable("not_configured"),
        Err(_) => return unavailable("failed"),
    };
    match crate::memory_store::session_project_ids(root) {
        Ok(_) => {}
        // A directory with no project has no roles; a line on every such session would be noise.
        Err(crate::memory_store::SessionProjectError::NoProject) => {
            return WakeResult {
                outcome: "no_project",
                text: None,
                resolution: None,
                lease: None,
            }
        }
        Err(crate::memory_store::SessionProjectError::Failed(_)) => return unavailable("failed"),
    }
    let ledger = match Ledger::with_transport(&url, &token, Box::new(WakeTransport { started })) {
        Ok(ledger) => ledger,
        Err(error) => return unavailable(failure_outcome(&error)),
    };
    let reason = no_claim_reason(
        std::env::var("CLAUDE_CODE_ENTRYPOINT").ok().as_deref(),
        std::env::var("CORT_WAKE_CLAIM").ok().as_deref(),
    );
    run_with(&ledger, root, session, source, model, None, reason)
}

/// [`run`] against a given ledger: the part tests drive with the in-memory remote.
/// `explicit` is a role asked for by name (`cort wake --role`, a later ticket); the hook passes
/// none, and an explicit role claims even under `no_claim` (a deliberate act, never a hook's).
/// `no_claim` is [`no_claim_reason`]'s answer: the session only reads the brief, though it still
/// renews a lease it already holds on resume and compact.
pub fn run_with(
    ledger: &Ledger,
    root: &Path,
    session: &str,
    source: Source,
    model: Option<&str>,
    explicit: Option<&str>,
    no_claim: Option<&'static str>,
) -> WakeResult {
    match wake(ledger, root, session, source, model, explicit, no_claim) {
        Ok(result) => result,
        Err(error) => unavailable(failure_outcome(&error)),
    }
}

/// What the lease step reported, for the lease line.
enum LeaseStep {
    Claimed,
    Renewed,
    Takeover {
        from: String,
        host: Option<String>,
        last_seen: String,
        slept: bool,
    },
    /// `role_held`: the live holder.
    Held {
        role: String,
        holder: String,
        host: Option<String>,
        last_seen: String,
    },
    /// Any other refusal (`role_not_permitted`), by code.
    Refused(String),
    /// Headless or `CORT_WAKE_CLAIM=0`: the brief only.
    NotClaimed(&'static str),
    /// A stale holder is never taken automatically: the brief names it and writes nothing.
    Idle {
        role: String,
        holder: String,
        host: Option<String>,
        last_seen: String,
    },
    /// Nothing to do, or nothing was held to renew.
    Nothing,
}

impl LeaseStep {
    fn tag(&self) -> &'static str {
        match self {
            LeaseStep::Claimed => "claimed",
            LeaseStep::Renewed => "renewed",
            LeaseStep::Takeover { .. } => "takeover",
            LeaseStep::Held { .. } | LeaseStep::Refused(_) => "refused",
            LeaseStep::Nothing | LeaseStep::NotClaimed(_) | LeaseStep::Idle { .. } => "none",
        }
    }
}

fn wake(
    ledger: &Ledger,
    root: &Path,
    session: &str,
    source: Source,
    model: Option<&str>,
    explicit: Option<&str>,
    no_claim: Option<&'static str>,
) -> Result<WakeResult, LedgerError> {
    let project = crate::memory_store::project(root).map_err(LedgerError::Message)?;
    let identity = Identity::new(Some(session), model, None)?;
    let events = role_store::read_events_with(ledger, &project)?;
    let now = crate::remind_store::now_ns()?;
    let cast = role::fold(events, now);
    let resolution = role::resolve_role(&cast, &identity.host, session, explicit);

    let held_roles = cast.held_by(session);
    // A session that holds a lease and is continuing (resume, compact) -- or already holds a live
    // one -- renews it and speaks about the role it holds, whatever the resolution says: its role
    // may have been unassigned, or every placement may be held by others, and it is still the
    // holder. An explicit role for a different post is a claim, not a renewal.
    let held_role: Option<String> = match &resolution {
        Resolution::Held { role } => Some(role.clone()),
        _ => held_roles.iter().map(|l| l.role.clone()).min(),
    };
    let continuing = held_role
        .as_ref()
        .filter(|held| {
            (source.continues() || matches!(resolution, Resolution::Held { .. }))
                && explicit.is_none_or(|e| e == held.as_str())
        })
        .cloned();
    let (role, how) = match (&continuing, &resolution) {
        (_, Resolution::Explicit { role }) => (Some(role.clone()), "explicit"),
        (Some(held), _) => (Some(held.clone()), "held"),
        (None, Resolution::Held { role }) => (Some(role.clone()), "held"),
        (None, Resolution::Assigned { role }) => (Some(role.clone()), "assigned"),
        (None, _) => (None, "unknown"),
    };

    // startup/clear claim the resolved role; resume/compact renew what the session holds and
    // claim again only when it holds nothing and the resolution is a placement. A claim is only
    // automatic where it takes a free post: a stale holder is reported, never taken (an idle
    // coordinator on watch is normal), and a headless session or CORT_WAKE_CLAIM=0 never claims.
    let step = match (&role, &continuing) {
        (None, _) => LeaseStep::Nothing,
        (Some(_), Some(_)) => match role_store::renew_with(root, &identity, None, ledger)? {
            outcome if outcome["outcome"] == "renewed" => LeaseStep::Renewed,
            _ => LeaseStep::Nothing,
        },
        (Some(role), None) if how == "explicit" => {
            claim_step(ledger, root, &identity, role, &cast)?
        }
        (Some(_), None) if no_claim.is_some() => LeaseStep::NotClaimed(no_claim.unwrap_or("")),
        (Some(role), None) => match cast.leases.get(role) {
            Some(lease) if lease.state == LeaseState::Stale && lease.session != session => {
                LeaseStep::Idle {
                    role: role.clone(),
                    holder: lease.session.clone(),
                    host: lease.host.clone(),
                    last_seen: lease.last_seen.clone(),
                }
            }
            _ => claim_step(ledger, root, &identity, role, &cast)?,
        },
    };

    // After a write the cast is read again, so the drift and coordinator lines describe what the
    // database holds now. A failed re-read keeps the earlier cast: the write already landed.
    let cast = match step {
        LeaseStep::Claimed | LeaseStep::Takeover { .. } | LeaseStep::Renewed => {
            match role_store::read_events_with(ledger, &project) {
                Ok(events) => role::fold(events, crate::remind_store::now_ns().unwrap_or(now)),
                Err(_) => cast,
            }
        }
        _ => cast,
    };

    let view = View {
        session,
        host: &identity.host,
        role: role.as_deref(),
        how,
        resolution: &resolution,
        step: &step,
        cast: &cast,
        now,
    };
    Ok(WakeResult {
        outcome: "injected",
        text: Some(render(&view)),
        resolution: Some(how),
        lease: Some(step.tag()),
    })
}

/// Claim `role` and classify the answer. A previous holder that is stale, or that slept, makes the
/// claim a takeover in the brief (`role_store::claim_with` reports only the stale case). A refusal
/// is a lease line, not a failure; a transport failure is one.
fn claim_step(
    ledger: &Ledger,
    root: &Path,
    identity: &Identity,
    role: &str,
    before: &Cast,
) -> Result<LeaseStep, LedgerError> {
    match role_store::claim_with(root, role, identity, None, ledger) {
        Ok(_) => {
            let previous = before
                .leases
                .get(role)
                .filter(|l| l.session != identity.session);
            Ok(match previous {
                Some(lease)
                    if lease.state == LeaseState::Stale
                        || (lease.state == LeaseState::Released && lease.ended_with_sleep) =>
                {
                    LeaseStep::Takeover {
                        from: lease.session.clone(),
                        host: lease.host.clone(),
                        last_seen: lease.last_seen.clone(),
                        slept: lease.ended_with_sleep,
                    }
                }
                _ => LeaseStep::Claimed,
            })
        }
        Err(LedgerError::Refused {
            code: "role_held",
            detail,
            ..
        }) => {
            let text = |key: &str| detail.get(key).and_then(Value::as_str).map(str::to_string);
            Ok(LeaseStep::Held {
                role: role.to_string(),
                holder: text("holder").unwrap_or_default(),
                host: text("holder_host"),
                last_seen: text("last_seen").unwrap_or_default(),
            })
        }
        Err(LedgerError::Refused { code, .. }) => Ok(LeaseStep::Refused(code.to_string())),
        Err(error) => Err(error),
    }
}

struct View<'a> {
    session: &'a str,
    host: &'a str,
    role: Option<&'a str>,
    how: &'static str,
    resolution: &'a Resolution,
    step: &'a LeaseStep,
    cast: &'a Cast,
    now: i128,
}

/// One value out of the shared database, safe to print on one line: control characters (and the
/// two Unicode line separators) become spaces.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn session8(session: &str) -> String {
    clean(&session.chars().take(8).collect::<String>())
}

fn local_time(ns: &str) -> String {
    ns.parse::<i128>()
        .map(crate::remind_snapshot::local_stamp)
        .unwrap_or_else(|_| "unknown time".to_string())
}

fn minutes_ago(now: i128, ns: &str) -> String {
    match ns.parse::<i128>() {
        Ok(then) => format!(
            "{} min ago",
            now.saturating_sub(then).max(0) / 60_000_000_000
        ),
        Err(_) => "an unknown time ago".to_string(),
    }
}

/// A brief section: the lines it prints when there is room, and the shorter ones when there is
/// not. Both are whole lines.
struct Section {
    full: Vec<String>,
    degraded: Vec<String>,
}

impl Section {
    fn fixed(lines: Vec<String>) -> Section {
        Section {
            degraded: lines.clone(),
            full: lines,
        }
    }
}

fn size(lines: &[String]) -> (usize, usize) {
    (lines.len(), lines.iter().map(|l| l.len() + 1).sum())
}

/// Head, then each section in order, then tail, inside both caps. Sections take their full form
/// front to back while everything after them can still be printed degraded; a result that cannot
/// fit even degraded falls back to the header, the session and the pointer.
fn assemble(head: Vec<String>, sections: Vec<Section>, tail: Vec<String>) -> String {
    let fits = |(lines, bytes): (usize, usize)| lines <= MAX_LINES && bytes <= MAX_BYTES;
    let add = |a: (usize, usize), b: (usize, usize)| (a.0 + b.0, a.1 + b.1);
    let mut later: Vec<(usize, usize)> = vec![(0, 0); sections.len() + 1];
    for i in (0..sections.len()).rev() {
        later[i] = add(later[i + 1], size(&sections[i].degraded));
    }
    let mut out = head;
    let fixed_tail = size(&tail);
    for (i, section) in sections.into_iter().enumerate() {
        let used = add(size(&out), fixed_tail);
        let with_full = add(add(used, size(&section.full)), later[i + 1]);
        out.extend(if fits(with_full) {
            section.full
        } else {
            section.degraded
        });
    }
    out.extend(tail);
    if !fits(size(&out)) {
        out = vec![
            HEADER.to_string(),
            out.get(1).cloned().unwrap_or_default(),
            "wake: the brief did not fit; run cort role who".to_string(),
            POINTER.to_string(),
        ];
    }
    out.join("\n")
}

fn render(view: &View) -> String {
    let head = vec![
        HEADER.to_string(),
        format!("session: {}", clean(view.session)),
        format!("host: {}", clean(view.host)),
    ];
    let definition = view.role.and_then(|r| view.cast.definitions.get(r));
    let mut sections = vec![
        role_section(view, definition),
        lease_section(view, definition),
    ];
    // HANDOFF SECTION (w4b): the continuation or adoption lines of §7.4 go here, between the
    // lease section and the checks. A section is `Section { full, degraded }`; degrade to a
    // count line plus `run cort handoff list`.
    // CHECKS SECTION (w4b): the assignments-probe output (§7.3) and one line per startup check
    // (§7.5) go here, after the handoff section, degrading to a count plus `run cort wake`.
    sections.retain(|s| !s.full.is_empty());
    assemble(head, sections, vec![POINTER.to_string()])
}

fn role_section(view: &View, definition: Option<&Definition>) -> Section {
    match (view.role, view.resolution) {
        (Some(role), _) => {
            let role_line = format!("role: {} ({})", clean(role), view.how);
            let Some(card) = definition else {
                return Section::fixed(vec![
                    role_line,
                    format!("card: not defined; run cort role define {}", clean(role)),
                ]);
            };
            let mut fields: Vec<String> = Vec::new();
            for (label, value) in [
                ("duties", &card.duties),
                ("keeps", &card.keeps),
                ("may", &card.may),
                ("must not", &card.must_not),
                ("answers to", &card.answers_to),
            ] {
                if let Some(value) = value {
                    fields.push(format!("{label}: {}", clean(value)));
                }
            }
            // The coordinator's own absence text has no reader; for every other role it is
            // shown beside the coordinator state, where it applies.
            if role == COORDINATOR {
                if let Some(value) = &card.if_coordinator_absent {
                    fields.push(format!("if coordinator absent: {}", clean(value)));
                }
            }
            let degraded = vec![
                role_line.clone(),
                format!(
                    "card: {} fields set; run cort role show {}",
                    fields.len(),
                    clean(role)
                ),
            ];
            let mut full = vec![role_line];
            full.extend(fields);
            Section { full, degraded }
        }
        (None, Resolution::Unknown { assigned, holders }) => {
            let ask = "ask the human which role this session should take".to_string();
            let mut lines = Vec::new();
            for name in assigned {
                let holder = holders.iter().find(|l| &l.role == name);
                lines.push(match holder {
                    Some(lease) => format!(
                        "- {}: held by {} on {}, last seen {}, {}",
                        clean(name),
                        session8(&lease.session),
                        clean(lease.host.as_deref().unwrap_or("-")),
                        local_time(&lease.last_seen),
                        lease.state.as_str()
                    ),
                    None => format!("- {}: free", clean(name)),
                });
            }
            let mut full = vec!["role: unknown".to_string()];
            let degraded_middle = if assigned.is_empty() {
                full.push("no role is assigned to this host".to_string());
                "no role is assigned to this host".to_string()
            } else {
                full.push("roles assigned to this host:".to_string());
                full.extend(lines);
                format!(
                    "{} roles assigned to this host ({} held); run cort role who",
                    assigned.len(),
                    holders.len()
                )
            };
            full.push(ask.clone());
            Section {
                degraded: vec!["role: unknown".to_string(), degraded_middle, ask],
                full,
            }
        }
        (None, _) => Section::fixed(vec!["role: unknown".to_string()]),
    }
}

fn lease_section(view: &View, definition: Option<&Definition>) -> Section {
    let mut always: Vec<String> = Vec::new();
    match view.step {
        LeaseStep::Claimed => always.push("lease: claimed".to_string()),
        LeaseStep::Renewed => always.push("lease: renewed".to_string()),
        LeaseStep::Takeover {
            from,
            host,
            last_seen,
            slept,
        } => always.push(format!(
            "lease: takeover from {} on {}, last seen {}, {}",
            session8(from),
            clean(host.as_deref().unwrap_or("-")),
            local_time(last_seen),
            if *slept {
                "ended with sleep"
            } else {
                "ended without sleep — run every probe"
            }
        )),
        LeaseStep::Held {
            role,
            holder,
            host,
            last_seen,
        } => always.push(format!(
            "lease: refused: {} held by {} on {}, last seen {}",
            clean(role),
            session8(holder),
            clean(host.as_deref().unwrap_or("-")),
            minutes_ago(view.now, last_seen)
        )),
        LeaseStep::Refused(code) => always.push(format!("lease: refused ({})", clean(code))),
        LeaseStep::NotClaimed(why) => always.push(format!("lease: not claimed ({})", clean(why))),
        LeaseStep::Idle {
            role,
            holder,
            host,
            last_seen,
        } => always.push(format!(
            "lease: {} holder {} on {} idle since {}; take over with --role {}",
            clean(role),
            session8(holder),
            clean(host.as_deref().unwrap_or("-")),
            local_time(last_seen),
            clean(role)
        )),
        LeaseStep::Nothing if view.role.is_some() => {
            always.push("lease: none held by this session".to_string())
        }
        LeaseStep::Nothing => {}
    }
    // Drift: only a lease this session holds, against the profile the role names.
    if let Some(lease) = view
        .role
        .and_then(|r| view.cast.leases.get(r))
        .filter(|l| l.session == view.session && !l.drift.is_empty())
    {
        always.push(format!(
            "drift: {} differs from the role profile; run cort role who",
            lease.drift.join(",")
        ));
    }
    // The coordinator's state, for anyone who is not the coordinator.
    let mut extra: Vec<String> = Vec::new();
    let mut pointer: Vec<String> = Vec::new();
    if view.role != Some(COORDINATOR) {
        let state = match view.cast.leases.get(COORDINATOR).map(|l: &Lease| l.state) {
            Some(LeaseState::Live) => "live",
            Some(LeaseState::Stale) => "stale",
            _ => "none",
        };
        always.push(format!("coordinator: {state}"));
        if state != "live" {
            if let Some(text) = definition.and_then(|d| d.if_coordinator_absent.as_deref()) {
                extra.push(format!("if coordinator absent: {}", clean(text)));
                pointer.push(format!(
                    "if coordinator absent: run cort role show {}",
                    clean(view.role.unwrap_or(""))
                ));
            }
        }
    }
    let mut full = always.clone();
    full.extend(extra);
    always.extend(pointer);
    Section {
        full,
        degraded: always,
    }
}

// ---------------------------------------------------------------------------------------------
// Lease renewal kick (PreToolUse)
// ---------------------------------------------------------------------------------------------

/// Minutes between renewals per session: §4's throttle.
pub const RENEW_INTERVAL_MS: i64 = 5 * 60 * 1000;

pub trait RenewSpawner {
    fn spawn(&mut self, session: &str, root: &Path, model: Option<&str>) -> std::io::Result<()>;
}

/// Spawns `cort role renew --background --session <id> --root <cwd> [--model <m>]` detached.
pub struct DetachedRenewSpawner;

impl RenewSpawner for DetachedRenewSpawner {
    fn spawn(&mut self, session: &str, root: &Path, model: Option<&str>) -> std::io::Result<()> {
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .args([
                "role",
                "renew",
                "--background",
                "--session",
                session,
                "--root",
            ])
            .arg(root);
        if let Some(model) = model.filter(|m| !m.is_empty()) {
            command.args(["--model", model]);
        }
        crate::heal::spawn_detached(command)
    }
}

/// The marker file for a session: `<dir>/<sha256(session)[..16]>`. A hash, so a session id never
/// becomes a path component.
fn marker_path(dir: &Path, session: &str) -> std::path::PathBuf {
    dir.join(&crate::memory::hash(session.as_bytes())[..16])
}

/// Admit one renewal per session per [`RENEW_INTERVAL_MS`]. `dir` is the marker directory
/// (`<memory data dir>/wake-renew`), `now_ms` the clock; both are parameters so a test can prove
/// the throttle without waiting. Returns the tag recorded on the fire's usage row. Never waits,
/// never prints, never fails the hook.
pub fn renew_kick_at(
    dir: &Path,
    session: &str,
    root: &Path,
    model: Option<&str>,
    now_ms: i64,
    spawner: &mut dyn RenewSpawner,
) -> &'static str {
    let marker = marker_path(dir, session);
    let previous = std::fs::read_to_string(&marker)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok());
    if previous.is_some_and(|last| now_ms >= last && now_ms - last < RENEW_INTERVAL_MS) {
        return "not_due";
    }
    // Touch before spawning, so two hooks racing on one session spawn at most about one child.
    if crate::data_dir::write_atomic(&marker, &now_ms.to_string()).is_err() {
        return "stamp_failed";
    }
    match spawner.spawn(session, root, model) {
        Ok(()) => "spawned",
        Err(_) => "spawn_failed",
    }
}

/// [`renew_kick_at`] for the live hook: skipped on a machine with no memory configuration, where
/// a renew could only fail.
pub fn renew_kick(session: &str, root: &Path, model: Option<&str>) -> &'static str {
    if !crate::memory_store::config_path().is_file() {
        return "not_configured";
    }
    renew_kick_at(
        &crate::data_dir::data_dir().join("wake-renew"),
        session,
        root,
        model,
        crate::usage::now_ms(),
        &mut DetachedRenewSpawner,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_envelope_fits_its_hook_limit() {
        let hook = Duration::from_secs(u64::from(crate::settings::HookEvent::Wake.timeout_secs()));
        assert!(WAKE_DEADLINE < WAKE_WATCHDOG);
        assert!(WAKE_WATCHDOG + WAKE_WRITE_GRACE < hook);
    }

    #[test]
    fn minutes_ago_saturates_instead_of_overflowing() {
        assert_eq!(
            minutes_ago(i128::MAX, "-5"),
            format!("{} min ago", i128::MAX / 60_000_000_000)
        );
        assert_eq!(minutes_ago(5, "10"), "0 min ago");
        assert_eq!(minutes_ago(5, "x"), "an unknown time ago");
    }

    #[test]
    fn assemble_degrades_later_sections_before_it_cuts_a_line() {
        let big = |n: usize| (0..n).map(|i| format!("line {i}")).collect::<Vec<_>>();
        let sections = vec![
            Section {
                full: big(70),
                degraded: vec!["count".into()],
            },
            Section::fixed(vec!["kept".into()]),
        ];
        let out = assemble(vec![HEADER.into()], sections, vec![POINTER.into()]);
        assert_eq!(out.lines().count(), 4);
        assert!(out.contains("count") && out.contains("kept"));
    }
}
