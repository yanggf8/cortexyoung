//! Wiring cort hooks into Claude Code `settings.json`, and taking them back out.
//!
//! This lives here rather than in `install.sh` for the reason the repo gives everywhere else: the
//! merge is logic, not plumbing. It has to preserve every hook the user already configured, be
//! idempotent across reinstalls, recognise its own entry after the binary moves, and refuse to
//! touch a file it cannot parse. A `jq` pipeline in bash would be a second implementation of that
//! with no tests attached, and `jq` is not a dependency the installer otherwise has.
//!
//! The tool hooks have matchers; SessionStart has none so recall runs for every session source.

use serde_json::{json, Map, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// What a call actually did. The installer prints this, so "nothing to do" and "changed something"
/// are different words rather than the same silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// No entry was there; one was added.
    Installed,
    /// Our entry was already there with the same command — the file was not written.
    AlreadyPresent,
    /// Our entry was there with a different command (the binary moved) — rewritten in place.
    Updated,
    /// Our entry was there and was taken out.
    Removed,
    /// Nothing of ours to remove — the file was not written.
    NotPresent,
}

impl Change {
    pub fn as_str(self) -> &'static str {
        match self {
            Change::Installed => "installed",
            Change::AlreadyPresent => "already_present",
            Change::Updated => "updated",
            Change::Removed => "removed",
            Change::NotPresent => "not_present",
        }
    }

    /// Did this call write the file? Drives whether the installer reports a change.
    pub fn wrote(self) -> bool {
        matches!(self, Change::Installed | Change::Updated | Change::Removed)
    }
}

#[derive(Debug)]
pub enum SettingsError {
    Io(io::Error),
    /// The file exists but is not JSON, or its root is not an object. Both are refusals, not
    /// repairs: overwriting a settings file we failed to understand is the one unrecoverable
    /// thing this module could do.
    Unparsable(String),
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SettingsError::Io(e) => write!(f, "{e}"),
            SettingsError::Unparsable(m) => write!(f, "{m}"),
        }
    }
}

impl From<io::Error> for SettingsError {
    fn from(e: io::Error) -> Self {
        SettingsError::Io(e)
    }
}

/// The tool whose fires `hook-suggest` records.
const MATCHER: &str = "Bash";

/// The tools whose payload `hook-refresh` reacts to -- the ones that change the tree.
///
/// A second event was added on 2026-09-03. The first one only ever *told* the agent the index was
/// behind, and measured that advice is worth almost nothing: 19 `index` runs against 2,700+ hook
/// fires in 90 days on this machine. Worse, the staleness it reports compares commits, so the whole
/// window in which a file is edited and not yet committed -- most of the time anyone is working --
/// looked fresh while the answers were already wrong.
///
/// `cort index --incremental` is cheap enough to run on every edit instead: measured 23-37ms when
/// nothing changed, ~206ms after one edited file, and it tracks file *content*, so it closes that
/// window rather than the commit-shaped half of it.
///
/// `Bash` is in the list, and it is the reason this constant is not just the edit tools. An agent
/// does not only edit through the harness's edit tools: a `python3 - <<PY` heredoc, a `sed -i`, a
/// `git checkout` all change the tree and none of them is an `Edit`. Measured on this repo on
/// 2026-09-03 -- a session that wrote most of its changes through shell went 2 hours and 3 commits
/// without firing this hook once, and the index sat at the head it held when the last `Write`
/// happened. That is the same blind spot the repo already names for formatting ("editing through
/// `sed`/`perl` formats nothing"), one organ over.
///
/// The cost of the wider net is bounded by the same measurement: a `Bash` call that changed nothing
/// is the 23-37ms case, which is what almost all of them are. Being silent and exiting 0 whatever
/// happens is what makes that trade payable -- an expensive or noisy hook on every shell command
/// would not be.
pub(crate) const EDIT_MATCHER: &str = "Bash|Edit|Write|MultiEdit|NotebookEdit";

/// Which hook an entry is, everywhere that has to tell them apart.
///
/// The subcommand is the discriminator, not the event name: in Kimi's flat `[[hooks]]` array both
/// of ours live in the same list and only the command line says which is which.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HookEvent {
    /// Before a matched tool call (`Bash`, plus Kimi's `Grep`): record the fire (thin trigger since
    /// 2026-10-25).
    Suggest,
    /// After an edit: bring the index up to the tree.
    Refresh,
    /// Recall reviewed project memory at session start or Kimi's first prompt.
    Recall,
    /// Show reminders that entered their window since they were last shown in this session, from
    /// a local snapshot (`UserPromptSubmit` on Claude Code and Codex).
    Remind,
    /// The session wake brief (roles, leases) at session start: a second `SessionStart` entry
    /// beside `Recall`, never merged into it (`docs/superpowers/specs/2026-12-09-cort-wake-design.md` §8).
    Wake,
    /// `PreCompact` (`cort hook-snap`): carry forward active snap items for each held role
    /// (silent `{}` and exit 0 on every path).
    Snap,
    /// `SessionEnd` (`cort hook-sleep`): write an `unhandled` sleep for unslept snap items and
    /// release the session's leases in one pipeline (silent `{}` and exit 0 on every path).
    Sleep,
    /// `PostCompact` after a manual `/compact` (`cort hook-continue`, #40): exit 2 with a notice
    /// on stderr wakes the idle session when its note names a next step; silent exit 0 otherwise.
    /// Its entry carries `asyncRewake`, without which exit 2 wakes nothing.
    Continue,
}

/// Every event we know, which is what JSON remove/prune and `ours_subcommand` recognise.
pub const EVENTS: [HookEvent; 8] = [
    HookEvent::Suggest,
    HookEvent::Refresh,
    HookEvent::Recall,
    HookEvent::Remind,
    HookEvent::Wake,
    HookEvent::Snap,
    HookEvent::Sleep,
    HookEvent::Continue,
];

/// Codex keeps five: `Remind` is wired from the `UserPromptSubmit` payload intercepted on 2026-12-09
/// (`docs/superpowers/specs/2026-11-14-remind-live-session-design.md`, "Stage 2: Codex"), and
/// `Wake` is the only wake event -- its `SessionStart` payload was intercepted on 2026-10-29, while
/// `Snap` and `Sleep` stay unwired because no `PreCompact` or `SessionEnd` payload was ever
/// intercepted, and the repo's rule is to wire only what an intercepted payload has shown.
const EVENTS_CODEX: [HookEvent; 5] = [
    HookEvent::Suggest,
    HookEvent::Refresh,
    HookEvent::Recall,
    HookEvent::Remind,
    HookEvent::Wake,
];

/// Kimi keeps three: its `UserPromptSubmit` entry is already `hook-recall`, and it gets no wake
/// event (it discards `SessionStart` output; its first-prompt variant is not built yet).
const EVENTS_KIMI: [HookEvent; 3] = [HookEvent::Suggest, HookEvent::Refresh, HookEvent::Recall];

/// Every harness we wire, in `HOOK_TARGETS` order. This is the one home for the list: main.rs
/// builds its format mapping from these indices, and `entry_shape_ok` dispatches on these
/// names — a fourth harness is added here and both consumers move in the same commit.
pub const HOOK_HARNESSES: [&str; 3] = ["claude-code", "codex", "kimi-code"];

/// Kimi recalls on UserPromptSubmit because it discards SessionStart output.
pub fn events_for(harness: &str) -> &'static [HookEvent] {
    match harness {
        "claude-code" => &EVENTS,
        "codex" => &EVENTS_CODEX,
        "kimi-code" => &EVENTS_KIMI,
        _ => &[],
    }
}

impl HookEvent {
    pub fn name(self) -> &'static str {
        match self {
            HookEvent::Suggest => "PreToolUse",
            HookEvent::Refresh => "PostToolUse",
            HookEvent::Recall => "SessionStart",
            HookEvent::Remind => "UserPromptSubmit",
            HookEvent::Wake => "SessionStart",
            HookEvent::Snap => "PreCompact",
            HookEvent::Sleep => "SessionEnd",
            HookEvent::Continue => "PostCompact",
        }
    }
    pub fn subcommand(self) -> &'static str {
        match self {
            HookEvent::Suggest => "hook-suggest",
            HookEvent::Refresh => "hook-refresh",
            HookEvent::Recall => "hook-recall",
            HookEvent::Remind => "hook-remind",
            HookEvent::Wake => "hook-wake",
            HookEvent::Snap => "hook-snap",
            HookEvent::Sleep => "hook-sleep",
            HookEvent::Continue => "hook-continue",
        }
    }
    /// Seconds the harness allows this hook before killing it: the one table all three dialects
    /// write and check, since what it must agree with is the hook and not the file format.
    ///
    /// The others write a row, kick collection or repair an index; their limit is here so a
    /// pathological case can never hold up a tool call. Recall waits for a shared database that
    /// cold-starts, so its limit has to hold `remote::RECALL_DEADLINE` (where the reading is) plus
    /// `RECALL_WATCHDOG_MARGIN` and `RECALL_WRITE_GRACE`; `recall_envelope_fits_its_hook_limit`
    /// keeps them in order.
    pub fn timeout_secs(self) -> u32 {
        match self {
            HookEvent::Recall | HookEvent::Wake => 15,
            HookEvent::Suggest
            | HookEvent::Refresh
            | HookEvent::Remind
            | HookEvent::Snap
            | HookEvent::Sleep
            | HookEvent::Continue => 5,
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pre" | "suggest" | "PreToolUse" => Some(HookEvent::Suggest),
            "post" | "refresh" | "PostToolUse" => Some(HookEvent::Refresh),
            "session" | "recall" | "SessionStart" => Some(HookEvent::Recall),
            "prompt" | "remind" => Some(HookEvent::Remind),
            "wake" => Some(HookEvent::Wake),
            "snap" => Some(HookEvent::Snap),
            "sleep" => Some(HookEvent::Sleep),
            "continue" => Some(HookEvent::Continue),
            _ => None,
        }
    }
    /// What `--event` calls this, so a report names an event the way the flag that sets it does.
    /// The inverse of `parse`'s first spelling, and `flag_name_round_trips` keeps it that way.
    pub fn flag_name(self) -> &'static str {
        match self {
            HookEvent::Suggest => "pre",
            HookEvent::Refresh => "post",
            HookEvent::Recall => "session",
            HookEvent::Remind => "prompt",
            HookEvent::Wake => "wake",
            HookEvent::Snap => "snap",
            HookEvent::Sleep => "sleep",
            HookEvent::Continue => "continue",
        }
    }
}
/// The default settings file, honouring the same override the installer uses for the skill
/// destination so a test (or a second agent home) never has to touch the real one.
pub fn default_settings_path() -> Option<PathBuf> {
    let home = std::env::var_os("CLAUDE_SKILL_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))?;
    Some(home.join("settings.json"))
}

/// Is this configured hook ours? Matched on the verb rather than the whole string, so an install
/// that moved the binary (`~/.cargo/bin` to `~/.local/bin`, say) updates one entry instead of
/// leaving two that both fire.
/// Recognising our own entry cannot be anchored to the end of the command line. A hook command is
/// shell and people write shell: `.../cort hook-suggest 2>/dev/null || true` is ours, and ending in
/// `|| true` made it read as somebody else's. That is not cosmetic -- it is how a machine ends up
/// with `--status` answering `wired: false` while the hook fires hundreds of times, and with every
/// redeploy appending one more copy instead of updating the one that is there. Match the subcommand
/// as a token, and keep it ours only when the token in front of it is the binary.
///
/// It equally cannot be a suffix test in the other direction. `hook-suggest` is only ever a
/// *subcommand* here: `cort hook-install` writes `<exe> hook-suggest`, two tokens, always. A path
/// that merely ends in `/hook-suggest` is somebody else's binary that happens to share the name,
/// and claiming it is not a mislabelling -- install rewrites the whole entry and remove deletes it,
/// so a vendor's `/opt/vendor/bin/hook-suggest --daemon` is silently destroyed by an unrelated
/// `./install.sh`. This module's first promise is that every hook the user already has survives,
/// and that promise is only ever as good as this predicate.
/// Is this entry ours *for this event*? Both of our commands pass the token rule below, and in
/// Kimi's flat
/// `[[hooks]]` array they sit in the same list -- so installing one must never rewrite the other.
pub(crate) fn is_ours_for(command: &str, event: HookEvent) -> bool {
    ours_subcommand(command) == Some(event)
}

/// Which of our subcommands a hook command line runs, by the same token rule.
pub(crate) fn ours_subcommand(command: &str) -> Option<HookEvent> {
    let tokens: Vec<&str> = command
        .split_whitespace()
        .map(|t| t.trim_matches(|c| c == '"' || c == '\''))
        .collect();
    tokens.iter().enumerate().find_map(|(i, t)| {
        let event = EVENTS.into_iter().find(|e| e.subcommand() == *t)?;
        let ok = match i.checked_sub(1).map(|prev| tokens[prev]) {
            // A bare `hook-suggest` resolved through PATH -- the one shape with no binary token in
            // front of it. Never a path: `/opt/vendor/bin/hook-suggest` is not this token at all.
            None => true,
            Some(prev) => prev == "cort" || prev.ends_with("/cort"),
        };
        ok.then_some(event)
    })
}

/// The one shape an entry of ours is allowed to have. Factored out because `install_hook` has to
/// be able to normalise an existing entry to it, not only to create one.
fn hook_command_entry(command: &str, event: HookEvent) -> Value {
    let mut entry = json!({
        "type": "command",
        "command": command,
        "timeout": event.timeout_secs(),
    });
    if event == HookEvent::Continue {
        entry["asyncRewake"] = json!(true);
    }
    entry
}

fn matcher_for(event: HookEvent) -> Option<&'static str> {
    match event {
        HookEvent::Suggest => Some(MATCHER),
        HookEvent::Refresh => Some(EDIT_MATCHER),
        HookEvent::Continue => Some("manual"),
        HookEvent::Recall
        | HookEvent::Remind
        | HookEvent::Wake
        | HookEvent::Snap
        | HookEvent::Sleep => None,
    }
}

fn hook_entry(command: &str, event: HookEvent) -> Value {
    let mut group = json!({ "hooks": [hook_command_entry(command, event)] });
    if let Some(matcher) = matcher_for(event) {
        group["matcher"] = json!(matcher);
    }
    group
}

pub(crate) fn read_root(path: &Path) -> Result<Map<String, Value>, SettingsError> {
    let raw = match fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e.into()),
    };
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    let v: Value = serde_json::from_str(&raw).map_err(|e| {
        SettingsError::Unparsable(format!("{} is not valid JSON: {e}", path.display()))
    })?;
    match v {
        Value::Object(m) => Ok(m),
        _ => Err(SettingsError::Unparsable(format!(
            "{} does not hold a JSON object at its root",
            path.display()
        ))),
    }
}

/// Write next to the target and rename, so an interrupted install cannot leave a half-written
/// settings file — that file is read by the harness on every session start.
pub(crate) fn write_root(path: &Path, root: &Map<String, Value>) -> Result<(), SettingsError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.cort-tmp");
    let mut body = serde_json::to_string_pretty(&Value::Object(root.clone()))
        .map_err(|e| SettingsError::Unparsable(e.to_string()))?;
    body.push('\n');
    fs::write(&tmp, body)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// One copy of the file as it was before the first change we make to it. Named with a timestamp
/// for the same reason the skill deploy log is: "what did the installer do, and when".
fn backup(path: &Path) -> Result<Option<PathBuf>, SettingsError> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    backup_as(path, &format!("json.bak.{stamp}"))
}

/// `backup` under a caller-chosen extension tail. Exists because one install can now write the
/// same file twice in the same second (the hook merge, then the sidecar sweep) and two
/// `.bak.<same stamp>` copies are one copy: the second `fs::copy` silently overwrites the first,
/// destroying the only snapshot of the pre-install state. The sweep calls this with a distinct
/// tail so the two backups can never collide.
pub(crate) fn backup_as(path: &Path, ext_tail: &str) -> Result<Option<PathBuf>, SettingsError> {
    if !path.exists() {
        return Ok(None);
    }
    let dest = path.with_extension(ext_tail);
    fs::copy(path, &dest)?;
    Ok(Some(dest))
}

/// The `PreToolUse` list, created when absent -- and refused, never replaced, when it is there with
/// the wrong shape.
///
/// Replacing it was the same unrecoverable act `SettingsError::Unparsable` exists to forbid, one
/// level in: a `hooks` that is a string is a file we do not understand, and overwriting it discards
/// data the user has no reason to go looking for. Claude Code's schema does not produce that shape,
/// which is precisely why nobody would notice.
fn event_list(
    root: &mut Map<String, Value>,
    event: HookEvent,
) -> Result<&mut Vec<Value>, SettingsError> {
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    if !hooks.is_object() {
        return Err(SettingsError::Unparsable(
            "`hooks` is present but is not an object; refusing to overwrite it".into(),
        ));
    }
    let obj = hooks.as_object_mut().expect("hooks is an object");
    let entry = obj
        .entry(event.name())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !entry.is_array() {
        return Err(SettingsError::Unparsable(format!(
            "`hooks.{}` is present but is not an array; refusing to overwrite it",
            event.name()
        )));
    }
    Ok(entry.as_array_mut().expect("the event list is an array"))
}

/// The outcome of a call, with the backup path when one was taken.
#[derive(Debug)]
pub struct Outcome {
    pub change: Change,
    pub backup: Option<PathBuf>,
}

/// Add (or refresh) the `PreToolUse` entry that runs `command`.
pub fn install_hook(
    path: &Path,
    command: &str,
    event: HookEvent,
) -> Result<Outcome, SettingsError> {
    let mut root = read_root(path)?;
    let list = event_list(&mut root, event)?;

    let canonical = hook_command_entry(command, event);
    let mut seen_ours = false;
    let mut found_same = false;
    let mut changed = false;
    let mut we_emptied: Vec<usize> = Vec::new();
    for (idx, group) in list.iter_mut().enumerate() {
        let mut ours_here = 0usize;
        let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            continue;
        };
        let before = hooks.len();
        hooks.retain_mut(|h| {
            let Some(cur) = h.get("command").and_then(Value::as_str) else {
                return true;
            };
            if !is_ours_for(cur, event) {
                return true;
            }
            // A file can already hold more than one of ours -- a hand-wired one did, which is what
            // firing the hook once per copy looks like. Keep the first, drop the rest, so that a
            // redeploy converges on one entry instead of adding to the pile.
            if seen_ours {
                changed = true;
                return false;
            }
            seen_ours = true;
            ours_here += 1;
            if *h == canonical {
                found_same = true;
            } else {
                // Normalise the whole entry, not just its command string. An entry of ours that
                // carries a hand-typed `if` condition covers less ground than the installer then
                // reports as wired, and a deployed state nobody can predict from the installer is
                // exactly what this module exists to rule out. Only entries of ours are touched.
                *h = canonical.clone();
                changed = true;
            }
            true
        });
        let remaining = hooks.len();
        if remaining == 0 && before > 0 {
            we_emptied.push(idx);
        }
        // `hooks` is not used past this point, so its borrow of `group` has ended and the group's
        // own `matcher` can be read and written here without a scope.
        //
        // It has to be checked here at all because `canonical` describes the *entry*, and the
        // matcher lives one level up on the group -- so an entry whose command was already current
        // reported `already_present` with the matcher never examined, on every redeploy, forever.
        // That is why widening `EDIT_MATCHER` updated Codex and Kimi and silently skipped Claude
        // Code. `settings_toml` was given this same repair earlier today; `settings_kimi` never
        // needed it, because its shape is flat and `matcher` is a field of the entry, so
        // `is_canonical` there compares it already. One defect, one module immune by shape, one
        // module fixed, and this one left.
        //
        // Only when the group holds our entry and nothing else: a matcher on a shared group is also
        // somebody else's routing, and rewriting it would silently re-aim their hook.
        if ours_here == 1
            && remaining == 1
            && (group.get("matcher").and_then(Value::as_str) != matcher_for(event)
                || (matcher_for(event).is_none() && group.get("matcher").is_some()))
        {
            if let Some(matcher) = matcher_for(event) {
                group["matcher"] = json!(matcher);
            } else if let Some(obj) = group.as_object_mut() {
                obj.remove("matcher");
            }
            changed = true;
            found_same = false;
        }
    }
    // Drop only the groups this call emptied, addressed by index. A blanket "remove every empty
    // group" reached the user's own empty groups as well -- an empty `{"matcher":"Read"}` they keep
    // for their own reasons vanished on an unrelated install, which is what the comment here used
    // to claim could not happen.
    for idx in we_emptied.iter().rev() {
        list.remove(*idx);
    }

    if found_same && !changed {
        return Ok(Outcome {
            change: Change::AlreadyPresent,
            backup: None,
        });
    }

    let change = if changed {
        Change::Updated
    } else {
        list.push(hook_entry(command, event));
        Change::Installed
    };
    let bak = backup(path)?;
    write_root(path, &root)?;
    Ok(Outcome {
        change,
        backup: bak,
    })
}

/// Take our entries back out, leaving every other hook — and any group we shared — intact.
///
/// Both events in one pass, and one backup: uninstalling is a single act, and writing the file
/// twice would leave a backup of a half-uninstalled state that nothing would ever want.
pub fn remove_hook(path: &Path) -> Result<Outcome, SettingsError> {
    if !path.exists() {
        return Ok(Outcome {
            change: Change::NotPresent,
            backup: None,
        });
    }
    let mut root = read_root(path)?;
    let mut removed = false;

    for event in EVENTS {
        let list = event_list(&mut root, event)?;
        let mut we_emptied: Vec<usize> = Vec::new();
        for (idx, group) in list.iter_mut().enumerate() {
            let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                continue;
            };
            let before = hooks.len();
            hooks.retain(|h| {
                !h.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|c| is_ours_for(c, event))
            });
            if hooks.len() != before {
                removed = true;
                if hooks.is_empty() {
                    we_emptied.push(idx);
                }
            }
        }
        // A group *this call* emptied was ours and goes. The sweep used to be unconditional, which
        // took the user's own empty groups with it -- and, once the event list was empty as a
        // result, the whole `hooks` key. Uninstalling our hook is not licence to tidy someone
        // else's file.
        for idx in we_emptied.iter().rev() {
            list.remove(*idx);
        }
    }

    if !removed {
        // `event_list` creates the key it was asked for, so a file we changed nothing in must not
        // be left carrying scaffolding this call invented.
        prune_empty_scaffolding(&mut root);
        return Ok(Outcome {
            change: Change::NotPresent,
            backup: None,
        });
    }
    // Leave no empty scaffolding behind: an install that added `hooks.PreToolUse` to a file that
    // had neither should not leave them once it is uninstalled.
    prune_empty_scaffolding(&mut root);

    let bak = backup(path)?;
    write_root(path, &root)?;
    Ok(Outcome {
        change: Change::Removed,
        backup: bak,
    })
}

/// Drop any of our event lists that are now empty, and `hooks` itself once nothing is left in it.
fn prune_empty_scaffolding(root: &mut Map<String, Value>) {
    let Some(h) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    for event in EVENTS {
        if h.get(event.name())
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            h.remove(event.name());
        }
    }
    if h.is_empty() {
        root.remove("hooks");
    }
}

/// Is our entry currently configured, and with which command? Used by `install.sh --check`, which
/// must be able to say "the hook is wired" without mutating anything.
pub fn installed_command(path: &Path, event: HookEvent) -> Option<String> {
    let root = read_root(path).ok()?;
    let list = root.get("hooks")?.get(event.name())?.as_array()?;
    for group in list {
        // `continue`, not `?`: a group without a hooks array is somebody else's malformed entry,
        // and letting it end the scan would report `wired: false` for an entry sitting right
        // after it.
        let Some(hooks) = group.get("hooks").and_then(Value::as_array) else {
            continue;
        };
        for h in hooks {
            if let Some(c) = h.get("command").and_then(Value::as_str) {
                if is_ours_for(c, event) {
                    return Some(c.to_string());
                }
            }
        }
    }
    None
}

/// Does the entry carrying exactly `expected_command` still have the shape this module writes
/// today? `--status` reports command and trust only, so a correct command with an obsolete
/// matcher reads wired — the exact false-pass CLAUDE.md §12-13 records (a matcher-only rewrite
/// left the command byte-identical and the hook aimed at a tool that never fires). This is the
/// check that sees the matcher.
fn entry_shape_ok_json(path: &Path, event: HookEvent, expected_command: &str) -> bool {
    let Ok(root) = read_root(path) else {
        return false;
    };
    let Some(list) = root
        .get("hooks")
        .and_then(|h| h.get(event.name()))
        .and_then(Value::as_array)
    else {
        return false;
    };
    for group in list {
        let Some(hooks) = group.get("hooks").and_then(Value::as_array) else {
            continue;
        };
        for h in hooks {
            if h.get("command").and_then(Value::as_str) == Some(expected_command) {
                return group.get("matcher").and_then(Value::as_str) == matcher_for(event)
                    && (matcher_for(event).is_some() || group.get("matcher").is_none())
                    && h.get("type").and_then(Value::as_str) == Some("command")
                    && h.get("timeout").and_then(Value::as_u64)
                        == Some(u64::from(event.timeout_secs()))
                    && (event != HookEvent::Continue || h["asyncRewake"] == true);
            }
        }
    }
    false
}

/// Shape verification dispatched by harness — the sibling of `HOOK_HARNESSES`, so both stay in
/// this one home. `false` for an unknown name is fail-closed on purpose: a harness added to
/// `HOOK_TARGETS` without wiring its shape check here reads Drifted forever, which is a visible
/// nag, instead of silently skipping the check that caught the §12-13 rewrite.
pub fn entry_shape_ok(
    harness: &str,
    path: &Path,
    event: HookEvent,
    expected_command: &str,
) -> bool {
    match harness {
        "claude-code" => entry_shape_ok_json(path, event, expected_command),
        "codex" => crate::settings_toml::entry_shape_ok(path, event, expected_command),
        "kimi-code" => crate::settings_kimi::entry_shape_ok(path, event, expected_command),
        _ => false,
    }
}
