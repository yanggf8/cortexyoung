//! Pure core of `cort role`: the role event model, the fold into a cast, and role resolution.
//! Nothing here touches the network or the disk.
//!
//! The model follows `remind.rs`: an append-only event table read leniently (a kind this version
//! does not know changes nothing), folded by a pure function, and a store module that only reads
//! and writes. The fold answers three things about a project: which roles exist
//! ([`fold`] → [`Cast::definitions`]), where each role should live ([`Cast::placements`]), and who
//! holds each role's lease right now ([`Cast::leases`]).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Minutes a lease stays live without a claim or a renew: `--stale-after`'s default.
pub const DEFAULT_STALE_AFTER_MINUTES: u32 = 30;

/// `--stale-after` bounds, in minutes: a lease that is stale at once, or never, is not a lease.
pub const MIN_STALE_AFTER_MINUTES: u32 = 1;
pub const MAX_STALE_AFTER_MINUTES: u32 = 1440;

/// `--priority` upper bound; the lower bound is 0.
pub const MAX_PRIORITY: u32 = 1_000_000;

/// The `--as` value that marks an event written by an agent-run accept line (#19 §2): a
/// proposal, never human authority.
pub const AGENT_PROPOSAL: &str = "agent-proposal";

/// The role name the coordinator lease and its authority belong to. Lived in `role_store` before
/// the proposal needed it in the pure core; `role_store` re-exports this one constant.
pub const COORDINATOR: &str = "coordinator";

/// Whether the event was written by an agent-run accept line (`--as agent-proposal`).
pub fn is_agent_proposal(event: &RoleEvent) -> bool {
    event.as_human.as_deref() == Some(AGENT_PROPOSAL)
}

/// A define's `--priority` when omitted: lower priorities resolve first.
pub const DEFAULT_PRIORITY: u32 = 100;

const NS_PER_MINUTE: i128 = 60_000_000_000;
const MAX_TEXT: usize = 600;
const MAX_NOTE: usize = 300;
/// A DNS name is at most 253 characters; macOS allows hostnames past Linux's 64 (a GitHub macOS
/// runner's exceeded 64 in CI run 48281615654), and a host must be able to place its own role.
const MAX_HOST: usize = 253;
const MAX_IDENTITY: usize = 200;
const MAX_SESSION: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoleEventKind {
    Define,
    Assign,
    Unassign,
    Claim,
    Renew,
    Release,
    /// Removes a role's card (a later `define` creates it afresh). A cort older than this kind
    /// reads it as `Unknown`, so on such a version the card still shows; that is acceptable.
    Undefine,
    /// A kind written by a newer cort. The fold keeps the event out of every answer: it changes
    /// no definition, no placement and no lease, so a newer cort's rows cannot break this one.
    #[serde(other)]
    Unknown,
}

/// The kind as it is spelled in a stored body.
pub fn kind_name(kind: RoleEventKind) -> &'static str {
    match kind {
        RoleEventKind::Define => "define",
        RoleEventKind::Assign => "assign",
        RoleEventKind::Unassign => "unassign",
        RoleEventKind::Claim => "claim",
        RoleEventKind::Renew => "renew",
        RoleEventKind::Release => "release",
        RoleEventKind::Undefine => "undefine",
        RoleEventKind::Unknown => "unknown",
    }
}

/// One stored role event body. `session` is the session the event speaks about: the claimant on a
/// claim or renew, and the holder whose lease a release ends (the acting session, when it released
/// another's lease, rides in `by`). A body of a kind this version does not know is read leniently;
/// a known kind whose fields do not parse is an error, exactly as reminders are read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleEvent {
    pub id: String,
    pub kind: RoleEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duties: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keeps: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub may: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub must_not: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_coordinator_absent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deputy: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_after: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// `--as human`, recorded, not verified.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "as")]
    pub as_human: Option<String>,
    pub recorded_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_machine_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// A body that is not JSON, or a known kind whose fields do not parse, is an error. A body whose
/// `kind` is not one this version knows is read leniently: its id, role and stamps are kept and it
/// changes nothing in the fold, so a newer cort's rows cannot break an older one.
pub fn parse_event(body: &str) -> Result<RoleEvent, String> {
    let error = match serde_json::from_str::<RoleEvent>(body) {
        Ok(event) => return Ok(event),
        Err(error) => error.to_string(),
    };
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| error.clone())?;
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
    match value.get("kind").and_then(|v| v.as_str()) {
        Some("define" | "assign" | "unassign" | "claim" | "renew" | "release" | "undefine")
        | None => return Err(error),
        Some(_) => {}
    }
    let id = text("id").ok_or_else(|| error.clone())?;
    Ok(RoleEvent {
        id,
        kind: RoleEventKind::Unknown,
        role: text("role"),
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
        recorded_at: text("recorded_at").unwrap_or_else(|| "0".to_string()),
        recorded_machine: text("recorded_machine"),
        recorded_machine_source: text("recorded_machine_source"),
        harness: text("harness"),
    })
}

/// Role names: `[a-z0-9][a-z0-9-]{0,39}`.
pub fn valid_role_name(role: &str) -> bool {
    let b = role.as_bytes();
    match b.first() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    b.len() <= 40
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// The refusal spelling of [`valid_role_name`].
pub fn check_role_name(role: &str) -> Result<(), String> {
    if valid_role_name(role) {
        Ok(())
    } else {
        Err(format!(
            "role_name_invalid: {role} (accepted: [a-z0-9][a-z0-9-]{{0,39}})"
        ))
    }
}

fn check(what: &str, value: &str, max: usize) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err(format!("role_control_chars: {what}"));
    }
    if value.chars().count() > max {
        return Err(format!("role_too_long: {what} exceeds {max} characters"));
    }
    Ok(())
}

/// `cort role define`'s arguments, validated before any network round trip.
#[derive(Clone, Debug, Default)]
pub struct DefineArgs {
    pub role: String,
    pub duties: Option<String>,
    pub keeps: Option<String>,
    pub may: Option<String>,
    pub must_not: Option<String>,
    pub answers_to: Option<String>,
    pub if_coordinator_absent: Option<String>,
    pub deputy: bool,
    pub model: Option<String>,
    pub account: Option<String>,
    pub host_kind: Option<String>,
    pub stale_after: Option<u32>,
    pub priority: Option<u32>,
    pub quote: Option<String>,
    /// `--as human|agent-proposal` (#19 §13.4); clap validates the value, the store records it.
    pub as_human: Option<String>,
}

/// Bounds for `define`: the role name (and `--answers-to`, which names a role), card text and
/// `--quote` at 600 characters, `--model`/`--account` at 200, control characters refused.
pub fn validate_define(args: &DefineArgs) -> Result<(), String> {
    check_role_name(&args.role)?;
    if let Some(minutes) = args.stale_after {
        if !(MIN_STALE_AFTER_MINUTES..=MAX_STALE_AFTER_MINUTES).contains(&minutes) {
            return Err(format!(
                "role_stale_after_invalid: {minutes} (accepted: {MIN_STALE_AFTER_MINUTES}..={MAX_STALE_AFTER_MINUTES} minutes)"
            ));
        }
    }
    if let Some(priority) = args.priority {
        if priority > MAX_PRIORITY {
            return Err(format!(
                "role_priority_invalid: {priority} (accepted: 0..={MAX_PRIORITY})"
            ));
        }
    }
    if let Some(role) = &args.answers_to {
        check_role_name(role)?;
    }
    for (what, value) in [
        ("duties", &args.duties),
        ("keeps", &args.keeps),
        ("may", &args.may),
        ("must_not", &args.must_not),
        ("if_coordinator_absent", &args.if_coordinator_absent),
        ("host_kind", &args.host_kind),
        ("quote", &args.quote),
        ("model", &args.model),
        ("account", &args.account),
    ] {
        if let Some(value) = value {
            check(
                what,
                value,
                if what == "model" || what == "account" {
                    MAX_IDENTITY
                } else {
                    MAX_TEXT
                },
            )?;
        }
    }
    Ok(())
}

/// A placement host: 1-253 characters, no control characters.
pub fn validate_host(host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err("role_host_invalid: host is empty".into());
    }
    check("host", host, MAX_HOST)
}

/// A session id: 1-128 characters, no control characters.
pub fn validate_session(session: &str) -> Result<(), String> {
    if session.is_empty() {
        return Err("role_session_invalid: session is empty".into());
    }
    check("session", session, MAX_SESSION)
}

/// `--model` and `--account` values on claim and renew: at most 200 characters, no control
/// characters.
pub fn validate_identity_field(what: &str, value: &str) -> Result<(), String> {
    check(what, value, MAX_IDENTITY)
}

/// A release's `--why`: at most 300 characters, no control characters.
pub fn validate_why(why: &str) -> Result<(), String> {
    check("why", why, MAX_NOTE)
}

/// The account of a session identity, from the parts §4 names: `--account`, else `CORT_ACCOUNT`,
/// else the last path component of `CLAUDE_CONFIG_DIR`, else `default`. The environment values are
/// passed in so this stays pure; a basename this build cannot use falls back to `default` rather
/// than refusing, because the account is advisory identity, never authority.
pub fn resolve_account(
    account: Option<&str>,
    env_account: Option<&str>,
    config_dir: Option<&str>,
) -> String {
    fn given(value: Option<&str>) -> Option<&str> {
        value
            .map(str::trim)
            .filter(|v| !v.is_empty() && validate_identity_field("account", v).is_ok())
    }
    if let Some(account) = given(account) {
        return account.to_string();
    }
    if let Some(account) = given(env_account) {
        return account.to_string();
    }
    config_dir
        .and_then(|dir| {
            std::path::Path::new(dir)
                .file_name()
                .and_then(|n| n.to_str())
        })
        .and_then(|base| given(Some(base)))
        .unwrap_or("default")
        .to_string()
}

/// One role's card, from the latest `define` (a field not given is absent, not inherited).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Definition {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duties: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keeps: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub may: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub must_not: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answers_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub if_coordinator_absent: Option<String>,
    pub deputy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_kind: Option<String>,
    /// Minutes; the `--stale-after` of the winning define, or the default.
    pub stale_after: u32,
    /// The winning define's `--priority`, or the default; lower resolves first.
    pub priority: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    /// The winning define's event id and instant.
    pub definition_id: String,
    pub defined_at: String,
}

/// Where a role should live: one row per (role, host) standing after every assign and unassign.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Placement {
    pub role: String,
    pub host: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaseState {
    Live,
    Stale,
    Released,
}

impl LeaseState {
    pub fn as_str(self) -> &'static str {
        match self {
            LeaseState::Live => "live",
            LeaseState::Stale => "stale",
            LeaseState::Released => "released",
        }
    }
}

/// The lease one role holds right now. `last_seen` is the newest claim or renew of the holding
/// session; `ended_with_sleep` says a release (or a sleep, which w2 writes as one) ended the lease.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Lease {
    pub role: String,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The harness the newest claim or renew carried (`--harness` or the hook payload),
    /// when it carried one; machine-readable `role who` surfaces it verbatim (#23).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// ns since the epoch, as stored.
    pub claimed_at: String,
    pub last_seen: String,
    /// The instant the lease goes stale (`last_seen + stale_after` under the definition
    /// standing at the read, the default when none), ns as a decimal string like
    /// `claimed_at`; `None` once released, when there is no expiry left to name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub state: LeaseState,
    pub ended_with_sleep: bool,
    /// A released lease only: when the release (or takeover) that ended it was recorded, ns as a
    /// decimal string, and its `why` as written (`taken_over` for a takeover). #39 reads them so a
    /// session that let a role go on purpose does not take it back on its next wake.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_why: Option<String>,
    /// `model` and `account` mismatches against the role's profile, for a live lease and only for
    /// the fields the profile names. Shown, never enforced.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<String>,
}

/// The whole cast of a project after folding every role event.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Cast {
    pub definitions: BTreeMap<String, Definition>,
    /// Each role's **first** define instant (ns as stored), the earliest define event ever
    /// recorded for it — not the winning one. Role resolution breaks priority ties with it.
    #[serde(skip)]
    pub first_defined_at: BTreeMap<String, String>,
    pub placements: BTreeSet<Placement>,
    pub leases: BTreeMap<String, Lease>,
    /// #19 §13.3's `role -> as` map: roles whose standing definition came from an agent-proposal
    /// define that the fold applied. Only `agent-proposal` is ever recorded — `human` authority is
    /// not tracked — and a later define without it, or an undefine, clears the entry.
    #[serde(skip)]
    pub proposed_definitions: BTreeSet<String>,
    /// #19 §13.3's `(role, host) -> as` map: placements that came from an agent-proposal assign
    /// the fold's guard let stand. A later assign without it, or an unassign, clears the entry.
    #[serde(skip)]
    pub proposed_placements: BTreeSet<Placement>,
}

impl Cast {
    /// The leases a session holds (live or stale, not released), by role name. §5's "the role this
    /// session holds" and §4's renew both read this.
    pub fn held_by(&self, session: &str) -> Vec<&Lease> {
        self.leases
            .values()
            .filter(|l| l.session == session && l.state != LeaseState::Released)
            .collect()
    }
}

fn ns(event: &RoleEvent) -> i128 {
    event.recorded_at.parse().unwrap_or(0)
}

fn order(a: &RoleEvent, b: &RoleEvent) -> std::cmp::Ordering {
    ns(a).cmp(&ns(b)).then_with(|| a.id.cmp(&b.id))
}

fn definition_from(event: &RoleEvent) -> Definition {
    Definition {
        role: event.role.clone().unwrap_or_default(),
        duties: event.duties.clone(),
        keeps: event.keeps.clone(),
        may: event.may.clone(),
        must_not: event.must_not.clone(),
        answers_to: event.answers_to.clone(),
        if_coordinator_absent: event.if_coordinator_absent.clone(),
        deputy: event.deputy.unwrap_or(false),
        model: event.model.clone(),
        account: event.account.clone(),
        host_kind: event.host_kind.clone(),
        stale_after: event.stale_after.unwrap_or(DEFAULT_STALE_AFTER_MINUTES),
        priority: event.priority.unwrap_or(DEFAULT_PRIORITY),
        quote: event.quote.clone(),
        definition_id: event.id.clone(),
        defined_at: event.recorded_at.clone(),
    }
}

/// The lease standing in one role's events: the claim that began the tenure and the newest claim
/// or renew inside it (`last_seen`, which also supplies host, model and account).
struct Holder<'a> {
    session: &'a str,
    claim: &'a RoleEvent,
    last_seen: &'a RoleEvent,
}

/// The tenure that ended most recently, and the release (or takeover) that ended it.
struct LastEnd<'a> {
    session: &'a str,
    claim: &'a RoleEvent,
    last_seen: &'a RoleEvent,
    why: Option<&'a str>,
    /// The event that ended the tenure: the release, or the claim that took it over.
    ended_by: &'a RoleEvent,
}

/// Fold every role event of a project into its cast.
///
/// * Definitions: the latest `define` per role wins wholesale (recorded_at, then id); an `undefine` removes the card
///   and its first-define instant, and a later `define` starts afresh. An agent-proposal `define`
///   is **ignored** when the role already has a definition at that point (#19 §13.1), so a race
///   with a human's define can never overwrite the human's card.
/// * Placements: every (role, host) whose latest event is an `assign` — except an agent-proposal
///   `assign`, which the fold ignores unless, at that event, its `session` holds the role's live
///   lease and no other host carries the role (#19 §13.1). The lease state is advanced in the
///   same time-ordered pass, so the guard asks who held the lease *then*, judged under the
///   `stale_after` of the definition standing at that event — as is every lease step; only
///   `finish()` judges live/stale at `now` under the final definition.
/// * Leases: a chronological state machine per role, see [`LeaseMachine::step`].
/// * Provenance: which definitions and placements came from an agent proposal, in the two §13.3
///   maps; a later event without `agent-proposal`, an `undefine` or an `unassign` clears an entry.
pub fn fold(events: Vec<RoleEvent>, now_ns: i128) -> Cast {
    let mut events = events;
    events.sort_by(order);
    let mut cast = Cast::default();
    let mut leases: BTreeMap<String, LeaseMachine> = BTreeMap::new();
    // One pass in (recorded_at, id) order (#19 r2): a define/undefine updates the standing
    // definition at its place in the order, and every assign guard and lease step below reads
    // the `stale_after` of the definition standing at that event (default when none), never
    // the final one. `finish()` still judges live/stale at `now` with the final definition.
    for event in &events {
        match event.kind {
            RoleEventKind::Undefine => {
                if let Some(role) = &event.role {
                    cast.definitions.remove(role);
                    cast.first_defined_at.remove(role);
                    cast.proposed_definitions.remove(role);
                }
                continue;
            }
            RoleEventKind::Define => {
                if let Some(role) = &event.role {
                    // Sorted ascending, so a later define replaces the earlier one wholesale, while
                    // the first define ever recorded keeps its instant for resolution ties. The
                    // agent-proposal guard reads the card standing at this event.
                    if is_agent_proposal(event) && cast.definitions.contains_key(role) {
                        continue;
                    }
                    cast.definitions
                        .insert(role.clone(), definition_from(event));
                    cast.first_defined_at
                        .entry(role.clone())
                        .or_insert_with(|| event.recorded_at.clone());
                    if is_agent_proposal(event) {
                        cast.proposed_definitions.insert(role.clone());
                    } else {
                        cast.proposed_definitions.remove(role);
                    }
                }
                continue;
            }
            _ => {}
        }
        let Some(role) = &event.role else {
            continue;
        };
        let stale_after_ns = i128::from(
            cast.definitions
                .get(role)
                .map_or(DEFAULT_STALE_AFTER_MINUTES, |d| d.stale_after),
        ) * NS_PER_MINUTE;
        match (event.kind, event.host.as_deref()) {
            (RoleEventKind::Assign, Some(host)) => {
                let stands = !is_agent_proposal(event)
                    || (event.session.as_deref().is_some_and(|session| {
                        leases.get(role).is_some_and(|state| {
                            state.holds_live(session, ns(event), stale_after_ns)
                        })
                    }) && !cast
                        .placements
                        .iter()
                        .any(|p| p.role == *role && p.host != host));
                let placement = Placement {
                    role: role.clone(),
                    host: host.to_string(),
                };
                if stands {
                    cast.placements.insert(placement.clone());
                    if is_agent_proposal(event) {
                        cast.proposed_placements.insert(placement);
                    } else {
                        cast.proposed_placements.remove(&placement);
                    }
                }
            }
            (RoleEventKind::Unassign, Some(host)) => {
                let placement = Placement {
                    role: role.clone(),
                    host: host.to_string(),
                };
                cast.placements.remove(&placement);
                cast.proposed_placements.remove(&placement);
            }
            _ => {}
        }
        if matches!(
            event.kind,
            RoleEventKind::Claim | RoleEventKind::Renew | RoleEventKind::Release
        ) {
            leases
                .entry(role.clone())
                .or_default()
                .step(event, stale_after_ns);
        }
    }
    for (role, state) in leases {
        if let Some(lease) = state.finish(&role, now_ns, cast.definitions.get(&role)) {
            cast.leases.insert(role, lease);
        }
    }
    cast
}

/// One role's lease, folded as a state machine over its claim, renew and release events in
/// `(recorded_at, id)` order (the events are already sorted that way; ties are impossible because
/// the id is part of the order). State: the current holder, and the tenure that ended last.
/// Extracted from the per-role loop so the placement fold (#19 §13.1) can ask, at each event,
/// who held the lease then ([`LeaseMachine::holds_live`]).
///
/// * `live(h, t)` is `t - h.last_seen < stale_after`.
/// * claim by S: with no holder, S already holding, or a holder that is not live at the claim's
///   instant, S becomes the holder (a takeover ends the previous tenure, recorded as `taken_over`).
///   A claim against another live holder is rejected: it changes nothing here, and the rejected
///   claimant writes its own release. A claim with `as: agent-proposal` (#19 §13.2) wins only with
///   no holder or the same session: a stale holder is never taken over, whatever the clocks say.
/// * renew by S: refreshes `last_seen` only when S is the holder, a stale own lease included;
///   anyone else's renew is ignored.
/// * release by S: ends the tenure only when S is the holder; anyone else's is ignored.
///
/// The result: a holder is `Live` or `Stale` by `live(holder, now)`; with none, the last ended
/// tenure is `Released` (`ended_with_sleep` when its why was `sleep`); with neither, no lease.
///
/// Clock skew: the order is each writer's own wall clock, not a shared one. A machine whose clock
/// lags writes events that sort before events it actually followed, so its claim can land before
/// the holder it raced and its renew before a takeover; the fold does not try to repair that.
#[derive(Default)]
struct LeaseMachine<'a> {
    holder: Option<Holder<'a>>,
    last_end: Option<LastEnd<'a>>,
}

impl<'a> LeaseMachine<'a> {
    /// Whether `session` holds this role's live lease at instant `t` (#19 §13.1's assign guard).
    fn holds_live(&self, session: &str, t: i128, stale_after_ns: i128) -> bool {
        self.holder.as_ref().is_some_and(|h| {
            h.session == session && t.saturating_sub(ns(h.last_seen)) < stale_after_ns
        })
    }

    fn step(&mut self, event: &'a RoleEvent, stale_after_ns: i128) {
        let live = |h: &Holder, t: i128| t.saturating_sub(ns(h.last_seen)) < stale_after_ns;
        let Some(session) = event.session.as_deref() else {
            return;
        };
        let t = ns(event);
        match event.kind {
            RoleEventKind::Claim => {
                let takes = match &self.holder {
                    None => true,
                    Some(h) if is_agent_proposal(event) => h.session == session,
                    Some(h) => h.session == session || !live(h, t),
                };
                if takes {
                    if let Some(h) = &self.holder {
                        if h.session != session {
                            self.last_end = Some(LastEnd {
                                session: h.session,
                                claim: h.claim,
                                last_seen: h.last_seen,
                                why: Some("taken_over"),
                                ended_by: event,
                            });
                        }
                    }
                    self.holder = Some(Holder {
                        session,
                        claim: event,
                        last_seen: event,
                    });
                }
            }
            RoleEventKind::Renew => {
                if let Some(h) = self.holder.as_mut().filter(|h| h.session == session) {
                    h.last_seen = event;
                }
            }
            RoleEventKind::Release => {
                if self.holder.as_ref().is_some_and(|h| h.session == session) {
                    if let Some(h) = self.holder.take() {
                        self.last_end = Some(LastEnd {
                            session: h.session,
                            claim: h.claim,
                            last_seen: h.last_seen,
                            why: event.why.as_deref(),
                            ended_by: event,
                        });
                    }
                }
            }
            RoleEventKind::Define
            | RoleEventKind::Assign
            | RoleEventKind::Unassign
            | RoleEventKind::Undefine
            | RoleEventKind::Unknown => {}
        }
    }

    fn finish(self, role: &str, now_ns: i128, definition: Option<&Definition>) -> Option<Lease> {
        let stale_after_ns =
            i128::from(definition.map_or(DEFAULT_STALE_AFTER_MINUTES, |d| d.stale_after))
                * NS_PER_MINUTE;
        let live = |h: &Holder, t: i128| t.saturating_sub(ns(h.last_seen)) < stale_after_ns;
        if let Some(h) = self.holder {
            let is_live = live(&h, now_ns);
            let seen = h.last_seen;
            return Some(Lease {
                role: role.to_string(),
                session: h.session.to_string(),
                host: seen.host.clone(),
                model: seen.model.clone(),
                harness: seen.harness.clone(),
                account: seen.account.clone(),
                claimed_at: ns(h.claim).to_string(),
                last_seen: ns(seen).to_string(),
                expires_at: Some((ns(seen) + stale_after_ns).to_string()),
                state: if is_live {
                    LeaseState::Live
                } else {
                    LeaseState::Stale
                },
                ended_with_sleep: false,
                ended_at: None,
                ended_why: None,
                drift: if is_live {
                    profile_drift(seen, definition)
                } else {
                    Vec::new()
                },
            });
        }
        let ended = self.last_end?;
        Some(Lease {
            role: role.to_string(),
            session: ended.session.to_string(),
            host: ended.last_seen.host.clone(),
            model: ended.last_seen.model.clone(),
            harness: ended.last_seen.harness.clone(),
            account: ended.last_seen.account.clone(),
            claimed_at: ns(ended.claim).to_string(),
            last_seen: ns(ended.last_seen).to_string(),
            expires_at: None,
            state: LeaseState::Released,
            ended_with_sleep: ended.why == Some("sleep"),
            ended_at: Some(ns(ended.ended_by).to_string()),
            ended_why: ended.why.map(str::to_string),
            drift: Vec::new(),
        })
    }
}

/// Which profiled fields a lease disagrees with, only where the profile names a field and the
/// lease carries one: an absent value on either side is unknown, not a mismatch.
fn profile_drift(seen: &RoleEvent, definition: Option<&Definition>) -> Vec<String> {
    let Some(definition) = definition else {
        return Vec::new();
    };
    let mut drift = Vec::new();
    if let (Some(want), Some(have)) = (&definition.model, &seen.model) {
        if want != have {
            drift.push("model".to_string());
        }
    }
    if let (Some(want), Some(have)) = (&definition.account, &seen.account) {
        if want != have {
            drift.push("account".to_string());
        }
    }
    drift
}

/// What `cort wake` (§7) resolves this session's role to, in its order: an explicit `--role` over
/// a role this session already holds live (a `resume`/`compact` must keep its role) over a role
/// assigned to this host whose lease is free or stale — ordered by the definition's priority
/// (lower first), then the role's **first** define time, then name, with a placement for a role
/// with no definition sorting last by name — over `unknown`, which carries the roles assigned to
/// this host and their holders so the brief can name them. Never database order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    Explicit {
        role: String,
    },
    Assigned {
        role: String,
    },
    Held {
        role: String,
    },
    Unknown {
        assigned: Vec<String>,
        holders: Vec<Lease>,
    },
}

pub fn resolve_role(cast: &Cast, host: &str, session: &str, explicit: Option<&str>) -> Resolution {
    if let Some(role) = explicit {
        return Resolution::Explicit {
            role: role.to_string(),
        };
    }
    // A session that already holds a live role keeps it: resume and compaction must not migrate
    // the session to a free placement mid-flight.
    if let Some(held) = cast
        .leases
        .values()
        .filter(|l| l.session == session && l.state == LeaseState::Live)
        .min_by_key(|l| l.role.as_str())
    {
        return Resolution::Held {
            role: held.role.clone(),
        };
    }
    let assigned: Vec<&Placement> = cast.placements.iter().filter(|p| p.host == host).collect();
    let open: Vec<&&Placement> = assigned
        .iter()
        .filter(|p| {
            cast.leases
                .get(p.role.as_str())
                .is_none_or(|l| l.state != LeaseState::Live)
        })
        .collect();
    // Priority from the winning define (a placement with no definition sorts as the worst), then
    // the first define ever recorded for the role, then the name — never database order.
    // `None` sorts after every `Some`, so an undefined role cannot collide with any priority.
    let rank = |p: &&Placement| {
        (
            cast.definitions
                .get(&p.role)
                .map(|d| d.priority)
                .map_or((1u8, 0u32), |priority| (0u8, priority)),
            cast.first_defined_at
                .get(&p.role)
                .and_then(|t| t.parse::<i128>().ok())
                .map_or((1u8, 0i128), |t| (0u8, t)),
            p.role.clone(),
        )
    };
    if let Some(pick) = open.iter().min_by_key(|p| rank(p)) {
        return Resolution::Assigned {
            role: pick.role.clone(),
        };
    }
    Resolution::Unknown {
        assigned: assigned.iter().map(|p| p.role.clone()).collect(),
        holders: assigned
            .iter()
            .filter_map(|p| cast.leases.get(p.role.as_str()))
            .filter(|l| l.state != LeaseState::Released)
            .cloned()
            .collect(),
    }
}

/// #19 §2's proposal for a session whose resolution is `unknown`: which role the brief should
/// propose, and whether any candidate is left. A pure function over the folded cast, unit-tested
/// without a network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proposal {
    /// §2's first row: no role is defined in the project, so the proposal is `coordinator`
    /// (whose card is therefore missing).
    Coordinator,
    /// §2's second row: roles are defined and none is placed on this host; the best unblocked
    /// one, ordered by the winning define's `--priority`, then the role's first-define time,
    /// then by name (#13 §7).
    Role(String),
    /// A candidate existed but every one is blocked (§2's first row with a blocked coordinator,
    /// and its third row): an unreleased lease (live or stale) or a placement on another host
    /// stands in the way. No proposal, no accept line.
    Blocked,
    /// §2's fourth row: roles are placed on this host and every one is held by others.
    Held,
}

/// A role is **blocked** when it has an unreleased lease (live or stale) or a placement on another
/// host than `host` (§2).
fn role_blocked(cast: &Cast, host: &str, role: &str) -> bool {
    cast.leases
        .get(role)
        .is_some_and(|l| l.state != LeaseState::Released)
        || cast
            .placements
            .iter()
            .any(|p| p.role == role && p.host != host)
}

pub fn propose(cast: &Cast, host: &str) -> Proposal {
    if cast.placements.iter().any(|p| p.host == host) {
        return Proposal::Held;
    }
    if cast.definitions.is_empty() {
        return if role_blocked(cast, host, COORDINATOR) {
            Proposal::Blocked
        } else {
            Proposal::Coordinator
        };
    }
    let rank = |role: &str| {
        (
            cast.definitions[role].priority,
            cast.first_defined_at
                .get(role)
                .and_then(|t| t.parse::<i128>().ok())
                .map_or((1u8, 0i128), |t| (0u8, t)),
            role.to_string(),
        )
    };
    match cast
        .definitions
        .keys()
        .filter(|role| !role_blocked(cast, host, role))
        .min_by_key(|role| rank(role))
    {
        Some(role) => Proposal::Role(role.clone()),
        None => Proposal::Blocked,
    }
}
