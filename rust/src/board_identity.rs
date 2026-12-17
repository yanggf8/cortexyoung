//! The board reader's identity (#32 part 1, spec
//! `docs/superpowers/specs/2026-12-17-wake-board-identity-design.md` §2).
//!
//! `aib pending --to-me` falls back to the host name, so a dispatch sent `To:` a tmux
//! session name is never shown to the session working under that name. Before any board
//! call cort now resolves **who is reading**: `AIB_NAME` when set, else claudecat's
//! registration for this tmux session, else the tmux session name, else the host. The
//! resolver is pure over plain inputs ([`ResolveInputs`]); the live reader
//! ([`live_inputs`]) gathers them inside the board thread's budget, so the tmux lookup
//! (up to 500 ms) never delays the pipeline, and it resolves git origins only for this
//! host's rows of this tmux session -- never for unrelated rows.
//!
//! A row whose dir does not resolve to a project is not evidence of anything: it counts
//! as unregistered, never as a conflict. A missing, stale or undecodable cache is no
//! rows. When this run's project is unknown (`project_id` `None`, a degraded
//! `cort zonein` path) a matched row still names the reader -- the foreign-project
//! conflict simply cannot be checked, and the basis says so
//! ([`BASIS_CLAUDECAT_UNCHECKED`]).

use std::collections::BTreeSet;
use std::path::PathBuf;

/// The basis word for an `AIB_NAME` identity (§2 row 4).
pub const BASIS_AIB_NAME: &str = "AIB_NAME";
/// The basis word for a claudecat registration (§2 row 5).
pub const BASIS_CLAUDECAT: &str = "claudecat registration";
/// The basis word for a claudecat registration read without this run's project: the
/// foreign-project conflict could not be checked.
pub const BASIS_CLAUDECAT_UNCHECKED: &str = "claudecat registration, project not checked";
/// The basis word for an unregistered tmux session (§2 row 6).
pub const BASIS_TMUX: &str = "tmux session, not registered in claudecat";
/// The basis word for the host-name fallback (§2 row 7).
pub const BASIS_HOST: &str = "host name only; mail to a session name is not seen";

/// A valid board name (§2): 1-64 chars of `[A-Za-z0-9-_.@]`.
pub fn valid_name(name: &str) -> bool {
    let chars = name.chars().count();
    (1..=64).contains(&chars) && name.chars().all(valid_name_char)
}

/// One character of the valid-name alphabet (public for the board-item match's
/// token-boundary test).
pub fn valid_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@')
}

/// Cell 10's env object as its `AIB_NAME` (the live cache stores the env as a JSON object
/// of strings, read 2026-12-17); undecodable is absent.
fn env_aib_name(raw: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    value.get("AIB_NAME")?.as_str().map(str::to_string)
}

/// Cell 17's aliases as a comma-joined list (the live cache stores a JSON array of
/// strings, read 2026-12-17); undecodable is absent.
fn aliases_list(raw: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let names: Vec<&str> = value
        .as_array()?
        .iter()
        .map(|entry| entry.as_str())
        .collect::<Option<Vec<&str>>>()?;
    // Checked one by one, before the join: an element holding a comma is not two names.
    let names: Vec<&str> = names.into_iter().filter(|name| valid_name(name)).collect();
    Some(names.join(","))
}

/// One claudecat cache row of this host, reduced to what the identity reads: the session
/// and window cells, the project id **when its dir resolves** (`None` is an unregistered
/// row), the row's dir, and the name cells (env `AIB_NAME`, group, aliases).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheRow {
    pub session: Option<String>,
    pub window: Option<String>,
    pub project_id: Option<String>,
    pub dir: Option<String>,
    pub env: Option<String>,
    pub group: Option<String>,
    pub aliases: Option<String>,
}

/// One side of an identity conflict, as the brief prints it: a name, where it came from,
/// and the project dir it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardConflict {
    pub name: String,
    pub source: String,
    pub dir: String,
}

/// The resolved identity: usable names with their basis, a conflict the caller must not
/// paper over (a conflict makes no board call), or no usable name at all (the host
/// fallback itself is not a valid name -- no call, and the line says to set `AIB_NAME`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Identity {
    Conflict(Vec<BoardConflict>),
    NoName,
    Names {
        names: Vec<String>,
        basis: &'static str,
    },
}

/// Everything the pure resolver needs, as plain values.
#[derive(Clone, Debug, Default)]
pub struct ResolveInputs {
    pub aib_name: Option<String>,
    pub tmux_target: Option<String>,
    pub host: String,
    pub project_id: Option<String>,
    pub rows: Vec<CacheRow>,
}

/// A comma-separated name list (`AIB_NAME`, aliases) as valid names, order kept.
fn split_names(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|name| valid_name(name))
        .map(str::to_string)
        .collect()
}

fn one_name(raw: Option<&str>) -> Vec<String> {
    raw.map(str::trim)
        .filter(|name| valid_name(name))
        .map(|name| vec![name.to_string()])
        .unwrap_or_default()
}

/// A row's names (§2): its env `AIB_NAME` when set, else session, group, aliases -- in
/// that order, deduplicated, invalid ones dropped. `exported_aib_name` replaces the
/// session name because that is the name claudecat exported as the board identity.
pub fn row_names(row: &CacheRow) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let push = |names: &mut Vec<String>, name: String| {
        if !names.contains(&name) {
            names.push(name);
        }
    };
    let env = row.env.as_deref().map(str::trim).filter(|e| !e.is_empty());
    if let Some(env) = env {
        for name in split_names(env) {
            push(&mut names, name);
        }
        return names;
    }
    for name in one_name(row.session.as_deref()) {
        push(&mut names, name);
    }
    for name in one_name(row.group.as_deref()) {
        push(&mut names, name);
    }
    if let Some(aliases) = row.aliases.as_deref() {
        for name in split_names(aliases) {
            push(&mut names, name);
        }
    }
    names
}

/// #30's row match over the resolved rows: exact session+window first, else same-session
/// rows with no window -- all of them, several projects included (the disagreement is a
/// conflict the resolver reports, never a fall-through). A named window is never a
/// wildcard. Without a tmux target no row matches. Rows whose dir did not resolve are
/// dropped here: they are not evidence of this project (§2), so they can never match,
/// conflict, or name the reader.
fn matched_rows<'a>(rows: &'a [CacheRow], tmux_target: Option<&str>) -> Vec<&'a CacheRow> {
    let Some(target) = tmux_target else {
        return Vec::new();
    };
    let (session, window) = match target.split_once(':') {
        Some((session, window)) => (session, Some(window)),
        None => (target, None),
    };
    let same_session = |row: &CacheRow| row.session.as_deref() == Some(session);
    let resolved = |row: &&CacheRow| row.project_id.is_some();
    let exact: Vec<&CacheRow> = rows
        .iter()
        .filter(|row| {
            same_session(row)
                && row
                    .window
                    .as_deref()
                    .is_some_and(|w| !w.is_empty() && Some(w) == window)
        })
        .filter(resolved)
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    rows.iter()
        .filter(|row| same_session(row) && row.window.as_deref().is_none_or(|w| w.is_empty()))
        .filter(resolved)
        .collect()
}

/// The resolver (§2's table, in order). See the module docs for the reading of each row.
pub fn resolve(inputs: &ResolveInputs) -> Identity {
    let env_names = inputs
        .aib_name
        .as_deref()
        .map(str::trim)
        .filter(|aib| !aib.is_empty())
        .map(split_names)
        .unwrap_or_default();
    let matched = matched_rows(&inputs.rows, inputs.tmux_target.as_deref());
    let row_candidate = |row: &CacheRow| BoardConflict {
        name: row_names(row).first().cloned().unwrap_or_default(),
        source: BASIS_CLAUDECAT.to_string(),
        dir: row
            .dir
            .clone()
            .or_else(|| row.project_id.clone())
            .unwrap_or_default(),
    };
    let mut candidates: Vec<BoardConflict> = matched.iter().map(|row| row_candidate(row)).collect();
    if !env_names.is_empty() {
        candidates.push(BoardConflict {
            name: env_names[0].clone(),
            source: BASIS_AIB_NAME.to_string(),
            dir: inputs.project_id.clone().unwrap_or_else(|| "-".to_string()),
        });
    }
    // Same-session rows that resolve to different projects disagree: a conflict listing
    // them all, whether or not this run's own project is known.
    let projects: BTreeSet<&str> = matched
        .iter()
        .map(|row| row.project_id.as_deref().unwrap_or_default())
        .collect();
    if projects.len() > 1 {
        return Identity::Conflict(candidates);
    }
    // Row 1: a matched row's dir resolves to another project. Checked before any row is
    // dropped for having no usable names: a foreign row conflicts even nameless.
    if let Some(project) = &inputs.project_id {
        if matched
            .iter()
            .any(|row| row.project_id.as_deref() != Some(project.as_str()))
        {
            return Identity::Conflict(candidates);
        }
    }
    // Row 2: the matched rows give more than one distinct name list (rows with no usable
    // names cannot name the reader; they only spoke above, as conflicts).
    let mut lists: Vec<Vec<String>> = Vec::new();
    for row in &matched {
        let names = row_names(row);
        if !names.is_empty() && !lists.contains(&names) {
            lists.push(names);
        }
    }
    if lists.len() > 1 {
        return Identity::Conflict(candidates);
    }
    // Row 3: AIB_NAME set, a matched row, and their first names differ.
    if !env_names.is_empty() && !lists.is_empty() && env_names[0] != lists[0][0] {
        return Identity::Conflict(candidates);
    }
    // Row 4: AIB_NAME set.
    if !env_names.is_empty() {
        return Identity::Names {
            names: env_names,
            basis: BASIS_AIB_NAME,
        };
    }
    // Row 5: a matched row. Without this run's project the foreign-project conflict
    // could not be checked, and the basis says so.
    if let Some(names) = lists.first() {
        return Identity::Names {
            names: names.clone(),
            basis: if inputs.project_id.is_some() {
                BASIS_CLAUDECAT
            } else {
                BASIS_CLAUDECAT_UNCHECKED
            },
        };
    }
    // Row 6: no matched row, the tmux session is a valid name.
    if let Some(target) = inputs.tmux_target.as_deref() {
        let session = target.split_once(':').map_or(target, |(s, _)| s);
        if valid_name(session) {
            return Identity::Names {
                names: vec![session.to_string()],
                basis: BASIS_TMUX,
            };
        }
    }
    // Row 7: the host name -- and no call at all when even that is not a valid name.
    if valid_name(&inputs.host) {
        Identity::Names {
            names: vec![inputs.host.clone()],
            basis: BASIS_HOST,
        }
    } else {
        Identity::NoName
    }
}

/// The live identity inputs, read inside the board thread's budget (§3): the tmux lookup
/// and the claudecat cache read happen here, in that thread, never on the pipeline.
/// `project_id` is this run's project when the caller knows it; `None` (a degraded
/// `cort zonein` path whose database read failed) keeps the row usable with the
/// project-not-checked basis. Git origins are resolved only for this host's rows of this
/// tmux session, never for unrelated rows.
pub(crate) fn live_inputs(project_id: Option<&str>) -> ResolveInputs {
    let tmux_target = crate::project_candidates::tmux_target();
    let host = crate::measure::host_name();
    let inputs = crate::project_candidates::Inputs {
        data_dir: crate::data_dir::data_dir(),
        claudecat_dir: crate::project_candidates::claudecat_data_dir(),
        indexed: Vec::new(),
        tmux_target: tmux_target.clone(),
        host: host.clone(),
        now_ns: crate::afk_snapshot::now_ns(),
        home: std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .unwrap_or_default(),
    };
    let session = tmux_target
        .as_deref()
        .and_then(|target| target.split_once(':'))
        .map(|(session, _)| session.to_string());
    let rows = crate::project_candidates::claudecat_session_rows(&inputs, session.as_deref())
        .into_iter()
        .map(|row| CacheRow {
            session: row.session,
            window: row.window,
            project_id: Some(row.project_id),
            dir: Some(row.dir),
            env: row.env.as_deref().and_then(env_aib_name),
            group: row.group,
            aliases: row.aliases.as_deref().and_then(aliases_list),
        })
        .collect();
    ResolveInputs {
        aib_name: std::env::var("AIB_NAME").ok(),
        tmux_target,
        host,
        project_id: project_id.map(str::to_string),
        rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alias_holding_a_comma_is_not_two_names() {
        assert_eq!(
            aliases_list(r#"["al1","a,b","al2"]"#).as_deref(),
            Some("al1,al2")
        );
    }
}
