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

/// A define's `--priority` when omitted: lower priorities resolve first.
pub const DEFAULT_PRIORITY: u32 = 100;

const NS_PER_MINUTE: i128 = 60_000_000_000;
const MAX_TEXT: usize = 600;
const MAX_NOTE: usize = 300;
const MAX_HOST: usize = 64;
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
        Some("define" | "assign" | "unassign" | "claim" | "renew" | "release") | None => {
            return Err(error)
        }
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
}

/// Bounds for `define`: the role name (and `--answers-to`, which names a role), card text and
/// `--quote` at 600 characters, `--model`/`--account` at 200, control characters refused.
pub fn validate_define(args: &DefineArgs) -> Result<(), String> {
    check_role_name(&args.role)?;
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

/// A placement host: 1-64 characters, no control characters.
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// ns since the epoch, as stored.
    pub claimed_at: String,
    pub last_seen: String,
    pub state: LeaseState,
    pub ended_with_sleep: bool,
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

/// One session's standing in one role's events: the claim that started its current tenure, and
/// the newest claim or renew inside it (`last_seen`).
struct Tenure<'a> {
    session: &'a str,
    claim: &'a RoleEvent,
    last_seen: &'a RoleEvent,
}

/// A release that ended a tenure, with what it ended.
struct Ended<'a> {
    session: &'a str,
    claim: Option<&'a RoleEvent>,
    last_seen: Option<&'a RoleEvent>,
    release: &'a RoleEvent,
}

/// Fold every role event of a project into its cast.
///
/// * Definitions: the latest `define` per role wins wholesale (recorded_at, then id).
/// * Placements: every (role, host) whose latest event is an `assign`.
/// * Leases: among the claims a release by that same session has not followed, the earliest claim
///   whose session is live at `now` wins (the concurrency rule); with no live claimant the newest
///   claim is the stale lease awaiting takeover; with no claim in play at all the lease is
///   `released`, and `ended_with_sleep` says whether the release that ended it was a sleep.
pub fn fold(events: Vec<RoleEvent>, now_ns: i128) -> Cast {
    let mut events = events;
    events.sort_by(order);
    let mut cast = Cast::default();
    for event in &events {
        if event.kind == RoleEventKind::Define {
            if let Some(role) = &event.role {
                // Sorted ascending, so a later define replaces the earlier one wholesale, while
                // the first define ever recorded keeps its instant for resolution ties.
                cast.definitions
                    .insert(role.clone(), definition_from(event));
                cast.first_defined_at
                    .entry(role.clone())
                    .or_insert_with(|| event.recorded_at.clone());
            }
        }
    }
    for event in &events {
        let pair = event.role.as_deref().zip(event.host.as_deref());
        match (event.kind, pair) {
            (RoleEventKind::Assign, Some((role, host))) => {
                cast.placements.insert(Placement {
                    role: role.to_string(),
                    host: host.to_string(),
                });
            }
            (RoleEventKind::Unassign, Some((role, host))) => {
                cast.placements.remove(&Placement {
                    role: role.to_string(),
                    host: host.to_string(),
                });
            }
            _ => {}
        }
    }
    let roles: BTreeSet<String> = events.iter().filter_map(|e| e.role.clone()).collect();
    for role in roles {
        let definition = cast.definitions.get(&role);
        if let Some(lease) = fold_lease(&events, &role, definition, now_ns) {
            cast.leases.insert(role, lease);
        }
    }
    cast
}

fn fold_lease(
    events: &[RoleEvent],
    role: &str,
    definition: Option<&Definition>,
    now_ns: i128,
) -> Option<Lease> {
    let mut sessions: BTreeSet<&str> = BTreeSet::new();
    for event in events {
        if event.kind == RoleEventKind::Claim && event.role.as_deref() == Some(role) {
            if let Some(session) = event.session.as_deref() {
                sessions.insert(session);
            }
        }
    }
    if sessions.is_empty() {
        return None;
    }
    let mut held: Vec<Tenure> = Vec::new();
    let mut ended: Vec<Ended> = Vec::new();
    for session in &sessions {
        // Walk this session's claim, renew and release events for the role in order: a claim
        // starts a tenure, a renew refreshes `last_seen` inside one, a release ends it.
        let mut tenure: Option<&RoleEvent> = None;
        let mut last_seen: Option<&RoleEvent> = None;
        for event in events {
            if event.role.as_deref() != Some(role) || event.session.as_deref() != Some(session) {
                continue;
            }
            match event.kind {
                RoleEventKind::Claim => {
                    tenure = Some(event);
                    last_seen = Some(event);
                }
                RoleEventKind::Renew => {
                    if tenure.is_some() {
                        last_seen = Some(event);
                    }
                }
                RoleEventKind::Release => {
                    ended.push(Ended {
                        session,
                        claim: tenure,
                        last_seen,
                        release: event,
                    });
                    tenure = None;
                    last_seen = None;
                }
                RoleEventKind::Define
                | RoleEventKind::Assign
                | RoleEventKind::Unassign
                | RoleEventKind::Unknown => {}
            }
        }
        if let (Some(claim), Some(seen)) = (tenure, last_seen) {
            held.push(Tenure {
                session,
                claim,
                last_seen: seen,
            });
        }
    }
    let stale_after_ns =
        i128::from(definition.map_or(DEFAULT_STALE_AFTER_MINUTES, |d| d.stale_after))
            * NS_PER_MINUTE;
    // The concurrency rule: the earliest live claim wins; a stale lease belongs to the newest
    // claimant (whoever took it over last); no claim in play means the lease was released.
    let winner = held
        .iter()
        .filter(|t| now_ns.saturating_sub(ns(t.last_seen)) < stale_after_ns)
        .min_by_key(|t| ns(t.claim))
        .or_else(|| held.iter().max_by_key(|t| ns(t.claim)))
        .map(|t| (t, now_ns.saturating_sub(ns(t.last_seen)) < stale_after_ns));
    let (tenure, state, drift) = match winner {
        Some((tenure, live)) => {
            let drift = if live {
                profile_drift(tenure.last_seen, definition)
            } else {
                Vec::new()
            };
            (
                tenure,
                if live {
                    LeaseState::Live
                } else {
                    LeaseState::Stale
                },
                drift,
            )
        }
        None => {
            let ended = ended
                .iter()
                .max_by_key(|e| ns(e.release))
                .map(|e| (e, e.claim, e.last_seen))?;
            let state = LeaseState::Released;
            let ended_with_sleep = ended.0.release.why.as_deref() == Some("sleep");
            return Some(Lease {
                role: role.to_string(),
                session: ended.0.session.to_string(),
                host: ended.2.or(ended.1).and_then(|e| e.host.clone()),
                model: ended.2.or(ended.1).and_then(|e| e.model.clone()),
                account: ended.2.or(ended.1).and_then(|e| e.account.clone()),
                claimed_at: ended.1.map(ns).unwrap_or(0).to_string(),
                last_seen: ended.2.map(ns).unwrap_or(0).to_string(),
                state,
                ended_with_sleep,
                drift: Vec::new(),
            });
        }
    };
    let seen = tenure.last_seen;
    Some(Lease {
        role: role.to_string(),
        session: tenure.session.to_string(),
        host: seen.host.clone(),
        model: seen.model.clone(),
        account: seen.account.clone(),
        claimed_at: ns(tenure.claim).to_string(),
        last_seen: ns(seen).to_string(),
        state,
        ended_with_sleep: false,
        drift,
    })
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
    let rank = |p: &&Placement| {
        (
            cast.definitions
                .get(&p.role)
                .map_or(u32::MAX, |d| d.priority),
            cast.first_defined_at
                .get(&p.role)
                .and_then(|t| t.parse::<i128>().ok())
                .unwrap_or(i128::MAX),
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
