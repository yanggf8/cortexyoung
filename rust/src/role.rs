//! The role events older versions of cort wrote into `project_roles`, and the session id check.
//! No version writes these events any more and no command shows them; `cort memory alias` still
//! reads them, so that a link whose removal would split one role's history is kept.
//! Nothing here touches the network or the disk.

use serde::{Deserialize, Serialize};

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
    Undefine,
    /// A kind this version does not know.
    #[serde(other)]
    Unknown,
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
/// `kind` is not one this version knows is read leniently: its id, role and stamps are kept.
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

fn check(what: &str, value: &str, max: usize) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err(format!("role_control_chars: {what}"));
    }
    if value.chars().count() > max {
        return Err(format!("role_too_long: {what} exceeds {max} characters"));
    }
    Ok(())
}

/// A session id: 1-128 characters, no control characters.
pub fn validate_session(session: &str) -> Result<(), String> {
    if session.is_empty() {
        return Err("role_session_invalid: session is empty".into());
    }
    check("session", session, MAX_SESSION)
}
