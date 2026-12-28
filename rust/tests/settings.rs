//! The settings merge, judged against the shape a real Claude Code settings.json has: other
//! people's hooks already in `PreToolUse`, and a file the installer must never make unreadable.

use cort::settings::{install_hook, installed_command, remove_hook, Change, HookEvent};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::Builder::new()
        .prefix("cort-settings-")
        .tempdir()
        .unwrap();
    let p = d.path().join("settings.json");
    (d, p)
}

fn read(p: &PathBuf) -> Value {
    serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap()
}

/// The observed shape on this machine: an unmatched group running `mos hook`.
fn with_existing_hooks(p: &PathBuf) {
    fs::write(
        p,
        serde_json::to_string_pretty(&json!({
            "permissions": { "allow": ["Bash(git status)"] },
            "hooks": {
                "SessionStart": [{"hooks": [{"type": "command", "command": "mos hook"}]}],
                "PreToolUse": [{"hooks": [{"type": "command", "command": "mos hook", "timeout": 5}]}],
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

#[test]
fn installs_into_a_file_that_does_not_exist_yet() {
    let (_d, p) = tmp();
    let out = install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    assert_eq!(out.change, Change::Installed);
    assert!(out.backup.is_none(), "nothing to back up");
    let v = read(&p);
    let group = &v["hooks"]["PreToolUse"][0];
    assert_eq!(group["matcher"], "Bash");
    assert_eq!(group["hooks"][0]["command"], "/bin/cort hook-suggest");
    assert_eq!(group["hooks"][0]["type"], "command");
}

#[test]
fn a_second_install_changes_nothing_and_does_not_rewrite() {
    let (_d, p) = tmp();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    let before = fs::read_to_string(&p).unwrap();
    let out = install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    assert_eq!(out.change, Change::AlreadyPresent);
    assert!(!out.change.wrote());
    assert_eq!(fs::read_to_string(&p).unwrap(), before);
    // and exactly one entry, not two
    assert_eq!(read(&p)["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
}

#[test]
fn every_hook_the_user_already_had_survives() {
    let (_d, p) = tmp();
    with_existing_hooks(&p);
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    let v = read(&p);
    assert_eq!(v["permissions"]["allow"][0], "Bash(git status)");
    assert_eq!(
        v["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        "mos hook"
    );
    let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 2, "ours is added beside theirs, not over it");
    assert_eq!(pre[0]["hooks"][0]["command"], "mos hook");
    assert_eq!(pre[1]["hooks"][0]["command"], "/bin/cort hook-suggest");
}

#[test]
fn session_start_preserves_foreign_hook_and_round_trips() {
    let (_d, p) = tmp();
    with_existing_hooks(&p);
    let body = fs::read_to_string(&p).unwrap();
    fs::write(&p, format!("{body}\n")).unwrap();
    let before = fs::read(&p).unwrap();
    let command = "/bin/cort hook-recall --harness claude-code";
    assert_eq!(
        install_hook(&p, command, HookEvent::Recall).unwrap().change,
        Change::Installed
    );
    let groups = read(&p)["hooks"]["SessionStart"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["hooks"][0]["command"], "mos hook");
    assert!(groups[1].get("matcher").is_none());
    assert_eq!(groups[1]["hooks"][0]["timeout"], 15);
    assert!(cort::settings::entry_shape_ok(
        "claude-code",
        &p,
        HookEvent::Recall,
        command
    ));
    let installed = fs::read(&p).unwrap();
    assert_eq!(
        install_hook(&p, command, HookEvent::Recall).unwrap().change,
        Change::AlreadyPresent
    );
    assert_eq!(fs::read(&p).unwrap(), installed);
    remove_hook(&p).unwrap();
    assert_eq!(fs::read(&p).unwrap(), before);
}

#[test]
fn session_reinstall_collapses_our_duplicates_and_repairs_matcher() {
    let (_d, p) = tmp();
    let command = "/bin/cort hook-recall --harness claude-code";
    install_hook(&p, command, HookEvent::Recall).unwrap();
    let mut root = read(&p);
    let groups = root["hooks"]["SessionStart"].as_array_mut().unwrap();
    groups[0]["matcher"] = json!("startup");
    let duplicate = groups[0].clone();
    groups.push(duplicate);
    fs::write(&p, serde_json::to_string_pretty(&root).unwrap()).unwrap();
    assert!(!cort::settings::entry_shape_ok(
        "claude-code",
        &p,
        HookEvent::Recall,
        command
    ));
    install_hook(&p, command, HookEvent::Recall).unwrap();
    let groups = read(&p)["hooks"]["SessionStart"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(groups.len(), 1);
    assert!(groups[0].get("matcher").is_none());
    assert!(cort::settings::entry_shape_ok(
        "claude-code",
        &p,
        HookEvent::Recall,
        command
    ));
}

#[test]
fn a_moved_binary_updates_the_entry_instead_of_adding_a_second_one() {
    let (_d, p) = tmp();
    install_hook(
        &p,
        "/home/u/.cargo/bin/cort hook-suggest",
        HookEvent::Suggest,
    )
    .unwrap();
    let out = install_hook(
        &p,
        "/home/u/.local/bin/cort hook-suggest",
        HookEvent::Suggest,
    )
    .unwrap();
    assert_eq!(out.change, Change::Updated);
    assert!(
        out.backup.is_some(),
        "a rewrite of an existing file is backed up"
    );
    let pre = read(&p)["hooks"]["PreToolUse"].as_array().unwrap().clone();
    assert_eq!(pre.len(), 1);
    assert_eq!(
        pre[0]["hooks"][0]["command"],
        "/home/u/.local/bin/cort hook-suggest"
    );
}

#[test]
fn remove_takes_ours_out_and_leaves_theirs() {
    let (_d, p) = tmp();
    with_existing_hooks(&p);
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    let out = remove_hook(&p).unwrap();
    assert_eq!(out.change, Change::Removed);
    let v = read(&p);
    let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0]["hooks"][0]["command"], "mos hook");
    assert_eq!(
        v["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        "mos hook"
    );
}

#[test]
fn uninstalling_a_hook_we_never_installed_writes_nothing() {
    let (_d, p) = tmp();
    with_existing_hooks(&p);
    let before = fs::read_to_string(&p).unwrap();
    let out = remove_hook(&p).unwrap();
    assert_eq!(out.change, Change::NotPresent);
    assert_eq!(fs::read_to_string(&p).unwrap(), before);
}

#[test]
fn remove_leaves_no_empty_scaffolding_in_a_file_that_had_no_hooks() {
    let (_d, p) = tmp();
    fs::write(&p, r#"{"permissions":{"allow":[]}}"#).unwrap();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    remove_hook(&p).unwrap();
    let v = read(&p);
    assert!(
        v.get("hooks").is_none(),
        "the key we added is the key we remove: {v}"
    );
    assert!(v.get("permissions").is_some());
}

#[test]
fn a_settings_file_we_cannot_parse_is_refused_not_overwritten() {
    let (_d, p) = tmp();
    fs::write(&p, "{ this is not json").unwrap();
    let err = install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap_err();
    assert!(format!("{err}").contains("not valid JSON"), "{err}");
    assert_eq!(fs::read_to_string(&p).unwrap(), "{ this is not json");
}

#[test]
fn check_can_report_the_wired_command_without_touching_the_file() {
    let (_d, p) = tmp();
    assert!(installed_command(&p, HookEvent::Suggest).is_none());
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    assert_eq!(
        installed_command(&p, HookEvent::Suggest).unwrap(),
        "/bin/cort hook-suggest"
    );
    remove_hook(&p).unwrap();
    assert!(installed_command(&p, HookEvent::Suggest).is_none());
}

/// The real `~/.claude/settings.json` on 2026-09-02: two hand-wired entries in one Bash group, each
/// ending in `2>/dev/null || true` and each narrowed by its own `if`. Anchoring recognition to the
/// end of the command line made all of this invisible.
fn with_hand_wired_duplicates(p: &PathBuf) {
    fs::write(
        p,
        serde_json::to_string_pretty(&json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [
                        {"type": "command", "command": "$HOME/.cargo/bin/cort hook-suggest 2>/dev/null || true", "if": "Bash(grep:*)", "timeout": 10},
                        {"type": "command", "command": "$HOME/.cargo/bin/cort hook-suggest 2>/dev/null || true", "if": "Bash(rg:*)", "timeout": 10},
                    ],
                }]
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

#[test]
fn a_command_with_a_redirection_suffix_is_still_ours() {
    let (_d, p) = tmp();
    with_hand_wired_duplicates(&p);
    // The bug this pins: `--status` answered `wired: false` on a machine whose hook was firing.
    assert_eq!(
        installed_command(&p, HookEvent::Suggest).unwrap(),
        "$HOME/.cargo/bin/cort hook-suggest 2>/dev/null || true"
    );
}

#[test]
fn a_redeploy_collapses_hand_wired_duplicates_to_one_entry() {
    let (_d, p) = tmp();
    with_hand_wired_duplicates(&p);
    let out = install_hook(
        &p,
        "/home/u/.cargo/bin/cort hook-suggest",
        HookEvent::Suggest,
    )
    .unwrap();
    assert_eq!(out.change, Change::Updated);
    let v = read(&p);
    let hooks = v["hooks"]["PreToolUse"][0]["hooks"].as_array().unwrap();
    assert_eq!(hooks.len(), 1, "two copies fire the hook twice: {v}");
    assert_eq!(hooks[0]["command"], "/home/u/.cargo/bin/cort hook-suggest");
    assert_eq!(v["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
}

#[test]
fn the_surviving_entry_keeps_no_hand_typed_condition() {
    let (_d, p) = tmp();
    with_hand_wired_duplicates(&p);
    install_hook(
        &p,
        "/home/u/.cargo/bin/cort hook-suggest",
        HookEvent::Suggest,
    )
    .unwrap();
    let v = read(&p);
    let entry = &v["hooks"]["PreToolUse"][0]["hooks"][0];
    // An `if: Bash(grep:*)` left in place means the hook covers grep alone while the installer
    // reports it wired for Bash -- less coverage than anyone reading the installer would predict.
    assert!(
        entry.get("if").is_none(),
        "stale condition survived: {entry}"
    );
    assert_eq!(entry["type"], "command");
    assert_eq!(entry["timeout"], 5);
}

#[test]
fn collapsing_duplicates_is_idempotent() {
    let (_d, p) = tmp();
    with_hand_wired_duplicates(&p);
    install_hook(
        &p,
        "/home/u/.cargo/bin/cort hook-suggest",
        HookEvent::Suggest,
    )
    .unwrap();
    let out = install_hook(
        &p,
        "/home/u/.cargo/bin/cort hook-suggest",
        HookEvent::Suggest,
    )
    .unwrap();
    assert_eq!(out.change, Change::AlreadyPresent);
    assert_eq!(out.backup, None);
}

#[test]
fn remove_takes_out_a_hand_wired_entry_too() {
    let (_d, p) = tmp();
    with_hand_wired_duplicates(&p);
    let out = remove_hook(&p).unwrap();
    assert_eq!(out.change, Change::Removed);
    assert!(installed_command(&p, HookEvent::Suggest).is_none());
    let v = read(&p);
    assert!(
        v.get("hooks").is_none(),
        "empty scaffolding left behind: {v}"
    );
}

#[test]
fn a_malformed_group_does_not_hide_the_entry_behind_it() {
    let (_d, p) = tmp();
    fs::write(
        p.as_path(),
        serde_json::to_string_pretty(&json!({
            "hooks": {
                "PreToolUse": [
                    {"matcher": "Bash"},
                    {"matcher": "Bash", "hooks": [{"type": "command", "command": "/bin/cort hook-suggest"}]},
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    // A `?` here used to end the whole scan on the first group, reporting not-wired.
    assert_eq!(
        installed_command(&p, HookEvent::Suggest).unwrap(),
        "/bin/cort hook-suggest"
    );
}

#[test]
fn a_command_merely_mentioning_the_word_is_not_ours() {
    let (_d, p) = tmp();
    fs::write(
        p.as_path(),
        serde_json::to_string_pretty(&json!({
            "hooks": {
                "PreToolUse": [{"hooks": [{"type": "command", "command": "echo hook-suggest >> /tmp/log"}]}]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(installed_command(&p, HookEvent::Suggest).is_none());
    remove_hook(&p).unwrap();
    let v = read(&p);
    assert_eq!(
        v["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "echo hook-suggest >> /tmp/log",
        "somebody else's hook was removed"
    );
}

/// The predicate is the whole of the "every hook you already have survives" promise. A vendor's
/// binary that happens to be named `hook-suggest` is not our subcommand, and claiming it is not a
/// label -- install rewrites the entry it claims and remove deletes it. The `echo hook-suggest`
/// case above guards a different seam: this one is a real path in the command position.
#[test]
fn a_third_party_binary_named_hook_suggest_is_not_ours() {
    let (_d, p) = tmp();
    let theirs = json!({"command": "/opt/vendor/bin/hook-suggest --daemon", "timeout": 30});
    fs::write(
        p.as_path(),
        serde_json::to_string_pretty(&json!({
            "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [theirs]}]}
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        installed_command(&p, HookEvent::Suggest).is_none(),
        "claimed a vendor binary"
    );

    install_hook(&p, "/x/cort hook-suggest", HookEvent::Suggest).unwrap();
    let v = read(&p);
    let hooks = v["hooks"]["PreToolUse"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["hooks"].as_array().unwrap().iter())
        .collect::<Vec<_>>();
    assert!(
        hooks
            .iter()
            .any(|h| h["command"] == "/opt/vendor/bin/hook-suggest --daemon" && h["timeout"] == 30),
        "the vendor's hook was rewritten: {v}"
    );
    assert!(
        hooks.iter().any(|h| h["command"] == "/x/cort hook-suggest"),
        "ours was not added: {v}"
    );

    remove_hook(&p).unwrap();
    let v = read(&p);
    assert_eq!(
        v["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "/opt/vendor/bin/hook-suggest --daemon",
        "the vendor's hook was deleted by our uninstall: {v}"
    );
}

/// `SettingsError::Unparsable` exists because overwriting a file we failed to understand is the one
/// unrecoverable thing this module can do. A `hooks` of the wrong type is that same file, one level
/// in -- it used to be replaced wholesale, and the user had no reason to go looking.
#[test]
fn a_hooks_key_of_the_wrong_type_is_refused_not_replaced() {
    let (_d, p) = tmp();
    let before = serde_json::to_string_pretty(&json!({
        "hooks": "oops-user-data",
        "permissions": {"allow": ["Bash(git status)"]}
    }))
    .unwrap();
    fs::write(p.as_path(), &before).unwrap();
    let err = install_hook(&p, "/x/cort hook-suggest", HookEvent::Suggest).unwrap_err();
    assert!(format!("{err}").contains("not an object"), "{err}");
    assert_eq!(
        fs::read_to_string(&p).unwrap(),
        before,
        "the file was written"
    );
}

#[test]
fn a_pretooluse_of_the_wrong_type_is_refused_not_replaced() {
    let (_d, p) = tmp();
    let before = serde_json::to_string_pretty(&json!({
        "hooks": {"PreToolUse": {"not": "an array"}}
    }))
    .unwrap();
    fs::write(p.as_path(), &before).unwrap();
    let err = install_hook(&p, "/x/cort hook-suggest", HookEvent::Suggest).unwrap_err();
    assert!(format!("{err}").contains("not an array"), "{err}");
    assert_eq!(
        fs::read_to_string(&p).unwrap(),
        before,
        "the file was written"
    );
}

/// Collapsing our own duplicates is not licence to tidy the file. An empty group the user keeps for
/// their own reasons used to vanish, because the sweep was "remove every empty group" gated on a
/// single flag rather than on which groups this call actually emptied.
#[test]
fn the_users_own_empty_group_survives_a_collapse() {
    let (_d, p) = tmp();
    fs::write(
        p.as_path(),
        serde_json::to_string_pretty(&json!({
            "hooks": {"PreToolUse": [
                {"matcher": "Read", "hooks": []},
                {"matcher": "Bash", "hooks": [{"command": "/a/cort hook-suggest || true"}]},
                {"matcher": "Bash", "hooks": [{"command": "/a/cort hook-suggest || true"}]},
            ]}
        }))
        .unwrap(),
    )
    .unwrap();
    install_hook(&p, "/x/cort hook-suggest", HookEvent::Suggest).unwrap();
    let pre = read(&p)["hooks"]["PreToolUse"].as_array().unwrap().clone();
    assert_eq!(
        pre.len(),
        2,
        "expected the Read group plus one of ours: {pre:?}"
    );
    assert_eq!(pre[0]["matcher"], "Read");
    assert!(pre[0]["hooks"].as_array().unwrap().is_empty());
}

#[test]
fn the_users_own_empty_group_survives_a_remove() {
    let (_d, p) = tmp();
    fs::write(
        p.as_path(),
        serde_json::to_string_pretty(&json!({
            "hooks": {"PreToolUse": [
                {"matcher": "Read", "hooks": []},
                {"matcher": "Bash", "hooks": [{"command": "/a/cort hook-suggest"}]},
            ]}
        }))
        .unwrap(),
    )
    .unwrap();
    remove_hook(&p).unwrap();
    let v = read(&p);
    let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 1, "the user's empty group went with ours: {v}");
    assert_eq!(pre[0]["matcher"], "Read");
}

/// The refresh hook watches the shell too, not only the edit tools.
///
/// An agent does not only edit through `Edit`/`Write`: a `python3 - <<PY` heredoc, a `sed -i`, a
/// `git checkout` all change the tree and none of them is an edit tool. Measured on this repo on
/// 2026-09-03 -- a session that wrote most of its changes through shell went two hours and three
/// commits without firing this hook once, and the index sat at the head it held when the last
/// `Write` happened, reporting `stale` on answers that were in fact correct and would have reported
/// fresh on answers that were not.
///
/// The negative half matters as much: the *pre* event must stay narrow. `hook-suggest` writes one
/// `usage.db` row and kicks collection per fire, and its fire count is the per-`Bash`-call demand
/// figure, so widening both would put a row and a kick on every edit in the session and change
/// what that figure counts.
#[test]
fn the_refresh_event_watches_the_shell_and_the_suggest_event_does_not() {
    let (_d, p) = tmp();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    install_hook(&p, "/bin/cort hook-refresh", HookEvent::Refresh).unwrap();
    let v = read(&p);

    let post = v["hooks"]["PostToolUse"][0]["matcher"].as_str().unwrap();
    for tool in ["Bash", "Edit", "Write", "MultiEdit", "NotebookEdit"] {
        assert!(
            post.contains(tool),
            "the refresh matcher must cover {tool}: {post:?}"
        );
    }

    let pre = v["hooks"]["PreToolUse"][0]["matcher"].as_str().unwrap();
    assert_eq!(
        pre, "Bash",
        "the suggest event counts Bash calls and must not fire on the edit tools"
    );
}

/// A redeploy repairs a stale matcher on the JSON side too.
///
/// The matcher lives on the group and `canonical` only ever describes the entry, so an entry whose
/// command was already current reported `already_present` with the matcher never examined -- on
/// every redeploy, forever. Reproduced on 2026-09-03 by widening `EDIT_MATCHER`: Codex and Kimi
/// picked it up and Claude Code silently did not. `settings_toml` had been given this repair hours
/// earlier and this module was not; `settings_kimi` never needed it, because its shape is flat and
/// `matcher` is a field of the entry its `is_canonical` already compares.
#[test]
fn a_redeploy_repairs_a_stale_matcher_even_when_the_command_is_unchanged() {
    let (_d, p) = tmp();
    fs::write(
        &p,
        serde_json::to_string_pretty(&serde_json::json!({
            "hooks": { "PostToolUse": [ {
                "matcher": "Edit|Write",
                "hooks": [ { "type": "command", "command": "/bin/cort hook-refresh", "timeout": 5 } ]
            } ] }
        }))
        .unwrap(),
    )
    .unwrap();

    let out = install_hook(&p, "/bin/cort hook-refresh", HookEvent::Refresh).unwrap();
    assert_eq!(
        out.change,
        Change::Updated,
        "an unchanged command must not report already_present while the matcher is stale"
    );
    let v = read(&p);
    assert_eq!(
        v["hooks"]["PostToolUse"][0]["matcher"].as_str(),
        Some("Bash|Edit|Write|MultiEdit|NotebookEdit")
    );
    assert_eq!(
        v["hooks"]["PostToolUse"].as_array().unwrap().len(),
        1,
        "repaired in place, not added beside"
    );

    // Converged: the next run has nothing left to do.
    assert_eq!(
        install_hook(&p, "/bin/cort hook-refresh", HookEvent::Refresh)
            .unwrap()
            .change,
        Change::AlreadyPresent
    );
}

/// A matcher on a group we share is somebody else's routing, and we do not re-aim it.
#[test]
fn a_shared_groups_matcher_is_left_alone_on_the_json_side() {
    let (_d, p) = tmp();
    fs::write(
        &p,
        serde_json::to_string_pretty(&serde_json::json!({
            "hooks": { "PostToolUse": [ {
                "matcher": "SomebodyElsesMatcher",
                "hooks": [
                    { "type": "command", "command": "mos hook" },
                    { "type": "command", "command": "/bin/cort hook-refresh", "timeout": 5 }
                ]
            } ] }
        }))
        .unwrap(),
    )
    .unwrap();

    install_hook(&p, "/bin/cort hook-refresh", HookEvent::Refresh).unwrap();
    let v = read(&p);
    assert_eq!(
        v["hooks"]["PostToolUse"][0]["matcher"].as_str(),
        Some("SomebodyElsesMatcher"),
        "rewriting a shared group's matcher would silently re-aim the other owner's hook"
    );
    assert_eq!(
        v["hooks"]["PostToolUse"][0]["hooks"][0]["command"].as_str(),
        Some("mos hook"),
        "their entry survives untouched"
    );
}

/// Shape verification: an entry whose COMMAND is exactly ours but whose matcher was rewritten
/// (byte-identical command — the §12-13 false-pass) must read NOT in shape, and the canonical
/// entry must read in shape. Without this, `--status`'s command comparison is the whole truth
/// and it cannot see the one rewrite that has already shipped broken once.
#[test]
fn an_entry_with_our_command_but_a_foreign_matcher_is_not_in_shape() {
    let (d, path) = tmp();
    let command = "/bin/cort hook-suggest --harness claude-code";
    install_hook(&path, command, HookEvent::Suggest).unwrap();
    assert!(cort::settings::entry_shape_ok(
        "claude-code",
        &path,
        HookEvent::Suggest,
        command
    ));
    // The canonical shape is what install_hook writes: matcher Bash, type command, timeout 5.
    let on_disk = fs::read_to_string(&path).unwrap();
    // serde_json pretty-prints with `": "`, and the closing quote keeps the needle off any
    // `Bash|...` alternation. Both spacings covered: pretty now, compact if serialization
    // ever changes.
    let rewritten = on_disk
        .replace(r#""matcher": "Bash""#, r#""matcher": "exec_command""#)
        .replace(r#""matcher":"Bash""#, r#""matcher":"exec_command""#);
    assert_ne!(on_disk, rewritten, "fixture rewrite must change the file");
    fs::write(&path, rewritten).unwrap();
    assert!(
        !cort::settings::entry_shape_ok("claude-code", &path, HookEvent::Suggest, command),
        "a matcher-only rewrite must fail the shape check"
    );
    // And a file that does not exist is never in shape (fail closed, never fail open).
    assert!(!cort::settings::entry_shape_ok(
        "claude-code",
        &d.path().join("absent.json"),
        HookEvent::Suggest,
        command
    ));
}

/// Claude Code wires eight events: the prompt reminder is a `UserPromptSubmit` group with no
/// matcher, and the three wake events (`SessionStart` beside recall, `PreCompact`, `SessionEnd`) are
/// groups of their own. Install-then-uninstall of all eight returns the file byte for byte.
#[test]
fn claude_code_wires_eight_events_and_round_trips_byte_for_byte() {
    let (_d, p) = tmp();
    with_existing_hooks(&p);
    let body = fs::read_to_string(&p).unwrap();
    fs::write(&p, format!("{body}\n")).unwrap();
    let before = fs::read(&p).unwrap();
    let events = cort::settings::events_for("claude-code");
    assert_eq!(events.len(), 8);
    assert!(events.contains(&HookEvent::Continue));
    assert!(events.contains(&HookEvent::Remind));
    for wake in [HookEvent::Wake, HookEvent::Snap, HookEvent::Sleep] {
        assert!(events.contains(&wake), "{wake:?}");
    }
    for &event in events {
        let command = format!("/bin/cort {} --harness claude-code", event.subcommand());
        install_hook(&p, &command, event).unwrap();
        assert!(cort::settings::entry_shape_ok(
            "claude-code",
            &p,
            event,
            &command
        ));
    }
    let groups = read(&p)["hooks"]["UserPromptSubmit"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(groups.len(), 1);
    assert!(groups[0].get("matcher").is_none());
    assert_eq!(
        groups[0]["hooks"][0]["command"],
        "/bin/cort hook-remind --harness claude-code"
    );
    // Wake is its own group beside recall's and the user's, never merged into either.
    let session = read(&p)["hooks"]["SessionStart"]
        .as_array()
        .unwrap()
        .clone();
    let commands: Vec<&str> = session
        .iter()
        .flat_map(|g| g["hooks"].as_array().unwrap())
        .filter_map(|h| h["command"].as_str())
        .collect();
    assert_eq!(
        commands,
        vec![
            "mos hook",
            "/bin/cort hook-recall --harness claude-code",
            "/bin/cort hook-wake --harness claude-code"
        ]
    );
    for group in &session[1..] {
        assert_eq!(group["hooks"].as_array().unwrap().len(), 1);
        assert!(group.get("matcher").is_none());
    }
    assert_eq!(
        read(&p)["hooks"]["PreCompact"][0]["hooks"][0]["command"],
        "/bin/cort hook-snap --harness claude-code"
    );
    assert_eq!(
        read(&p)["hooks"]["SessionEnd"][0]["hooks"][0]["command"],
        "/bin/cort hook-sleep --harness claude-code"
    );
    // A second pass changes nothing.
    let installed = fs::read(&p).unwrap();
    for &event in events {
        let command = format!("/bin/cort {} --harness claude-code", event.subcommand());
        assert_eq!(
            install_hook(&p, &command, event).unwrap().change,
            Change::AlreadyPresent
        );
    }
    assert_eq!(fs::read(&p).unwrap(), installed);
    remove_hook(&p).unwrap();
    assert_eq!(fs::read(&p).unwrap(), before);
}

#[test]
fn codex_gets_remind_and_wake_only_kimi_none_and_kimi_refuses_the_prompt_reminder() {
    // Codex: its SessionStart and UserPromptSubmit payloads were intercepted, PreCompact and
    // SessionEnd never were.
    assert_eq!(cort::settings::events_for("codex").len(), 5);
    assert!(cort::settings::events_for("codex").contains(&HookEvent::Wake));
    assert!(!cort::settings::events_for("codex").contains(&HookEvent::Snap));
    assert!(!cort::settings::events_for("codex").contains(&HookEvent::Sleep));
    assert_eq!(cort::settings::events_for("kimi-code").len(), 3);
    for wake in [HookEvent::Wake, HookEvent::Snap, HookEvent::Sleep] {
        assert!(!cort::settings::events_for("kimi-code").contains(&wake));
    }
    assert!(cort::settings::events_for("codex").contains(&HookEvent::Remind));
    assert!(!cort::settings::events_for("kimi-code").contains(&HookEvent::Remind));
    let (d, _) = tmp();
    let toml = d.path().join("config.toml");
    let kimi = d.path().join("kimi.toml");
    assert!(cort::settings_kimi::install_hook(
        &kimi,
        "/bin/cort hook-remind --harness kimi-code",
        HookEvent::Remind
    )
    .is_err());
    // What a harness does not ship is refused, not written.
    for (event, name) in [
        (HookEvent::Snap, "hook-snap"),
        (HookEvent::Sleep, "hook-sleep"),
        (HookEvent::Continue, "hook-continue"),
    ] {
        assert!(cort::settings_toml::install_hook(
            &toml,
            &format!("/bin/cort {name} --harness codex"),
            event
        )
        .is_err());
    }
    for (event, name) in [
        (HookEvent::Wake, "hook-wake"),
        (HookEvent::Snap, "hook-snap"),
        (HookEvent::Sleep, "hook-sleep"),
        (HookEvent::Continue, "hook-continue"),
    ] {
        assert!(cort::settings_kimi::install_hook(
            &kimi,
            &format!("/bin/cort {name} --harness kimi-code"),
            event
        )
        .is_err());
    }
    assert!(!toml.exists() && !kimi.exists(), "a refusal writes nothing");
}

#[test]
fn prompt_parses_to_the_remind_event_and_only_prompt_and_remind_do() {
    assert_eq!(HookEvent::parse("prompt"), Some(HookEvent::Remind));
    assert_eq!(HookEvent::parse("remind"), Some(HookEvent::Remind));
    assert_eq!(HookEvent::parse("UserPromptSubmit"), None);
    assert_eq!(HookEvent::Remind.flag_name(), "prompt");
    assert_eq!(HookEvent::Remind.name(), "UserPromptSubmit");
    assert_eq!(HookEvent::Remind.subcommand(), "hook-remind");
}

/// Only recall reads a database that cold-starts; every other hook keeps the short limit.
#[test]
fn only_the_recall_entry_gets_the_longer_timeout() {
    let (_d, p) = tmp();
    for &event in cort::settings::events_for("claude-code") {
        let command = format!("/bin/cort {} --harness claude-code", event.subcommand());
        install_hook(&p, &command, event).unwrap();
        let want = if matches!(event, HookEvent::Recall | HookEvent::Wake) {
            15
        } else {
            5
        };
        // Wake shares `SessionStart` with recall, so each entry is found by its own command.
        let groups = read(&p)["hooks"][event.name()].as_array().unwrap().clone();
        let entry = groups
            .iter()
            .flat_map(|g| g["hooks"].as_array().unwrap())
            .find(|h| h["command"] == command.as_str())
            .unwrap()
            .clone();
        assert_eq!(entry["timeout"], want, "{event:?}");
    }
}

/// Every machine installed before 2026-11-24 carries a recall entry with the 5 s limit. It is ours,
/// so it is rewritten where it stands: not duplicated, and nothing around it moves.
#[test]
fn an_old_five_second_recall_entry_is_rewritten_in_place() {
    let (_d, p) = tmp();
    let command = "/bin/cort hook-recall --harness claude-code";
    let foreign = |c: &str| json!({"hooks": [{"type": "command", "command": c, "timeout": 5}]});
    let file = |timeout: u64| {
        let root = json!({"hooks": {"SessionStart": [
            foreign("first hook"),
            {"hooks": [{"type": "command", "command": command, "timeout": timeout}]},
            foreign("last hook"),
        ]}});
        format!("{}\n", serde_json::to_string_pretty(&root).unwrap())
    };
    fs::write(&p, file(5)).unwrap();
    let in_shape = || cort::settings::entry_shape_ok("claude-code", &p, HookEvent::Recall, command);
    assert!(!in_shape());
    assert_eq!(
        install_hook(&p, command, HookEvent::Recall).unwrap().change,
        Change::Updated
    );
    assert_eq!(fs::read_to_string(&p).unwrap(), file(15));
    assert!(in_shape());
    assert_eq!(
        install_hook(&p, command, HookEvent::Recall).unwrap().change,
        Change::AlreadyPresent
    );
    remove_hook(&p).unwrap();
    let left = read(&p);
    assert_eq!(
        left["hooks"]["SessionStart"],
        json!([foreign("first hook"), foreign("last hook")])
    );
}

/// The wake spellings parse to their events, the flag name is the inverse of the first spelling,
/// and each event names its harness event and subcommand.
#[test]
fn the_wake_events_name_parse_and_round_trip() {
    for (flag, event, name, sub) in [
        ("wake", HookEvent::Wake, "SessionStart", "hook-wake"),
        ("snap", HookEvent::Snap, "PreCompact", "hook-snap"),
        ("sleep", HookEvent::Sleep, "SessionEnd", "hook-sleep"),
        (
            "continue",
            HookEvent::Continue,
            "PostCompact",
            "hook-continue",
        ),
    ] {
        assert_eq!(HookEvent::parse(flag), Some(event));
        assert_eq!(event.flag_name(), flag);
        assert_eq!(event.name(), name);
        assert_eq!(event.subcommand(), sub);
    }
    // Recall still owns the bare SessionStart spelling.
    assert_eq!(HookEvent::parse("SessionStart"), Some(HookEvent::Recall));
}

/// Wake is a second `SessionStart` entry: reinstalling either one never rewrites the other, a
/// recall entry keeps its own group, and removal takes both and nothing else.
#[test]
fn wake_and_recall_share_session_start_without_touching_each_other() {
    let (_d, p) = tmp();
    with_existing_hooks(&p);
    let recall = "/bin/cort hook-recall --harness claude-code";
    let wake = "/bin/cort hook-wake --harness claude-code";
    install_hook(&p, recall, HookEvent::Recall).unwrap();
    install_hook(&p, wake, HookEvent::Wake).unwrap();
    let both = fs::read(&p).unwrap();
    assert_eq!(
        install_hook(&p, recall, HookEvent::Recall).unwrap().change,
        Change::AlreadyPresent
    );
    assert_eq!(
        install_hook(&p, wake, HookEvent::Wake).unwrap().change,
        Change::AlreadyPresent
    );
    assert_eq!(fs::read(&p).unwrap(), both);
    assert_eq!(
        installed_command(&p, HookEvent::Recall).as_deref(),
        Some(recall)
    );
    assert_eq!(
        installed_command(&p, HookEvent::Wake).as_deref(),
        Some(wake)
    );
    // A moved binary rewrites wake in place and leaves recall byte for byte.
    let moved = "/other/cort hook-wake --harness claude-code";
    assert_eq!(
        install_hook(&p, moved, HookEvent::Wake).unwrap().change,
        Change::Updated
    );
    assert_eq!(
        installed_command(&p, HookEvent::Recall).as_deref(),
        Some(recall)
    );
    assert_eq!(
        installed_command(&p, HookEvent::Wake).as_deref(),
        Some(moved)
    );
    let session = read(&p)["hooks"]["SessionStart"].as_array().unwrap().len();
    assert_eq!(session, 3, "the user's group, recall's, wake's");
    remove_hook(&p).unwrap();
    let after = read(&p);
    assert_eq!(after["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
    assert!(after["hooks"].get("PreCompact").is_none());
    assert!(after["hooks"].get("SessionEnd").is_none());
}

/// `--status` reads the shape too: a wake entry with the pre-wake 5 s limit (or a stray matcher)
/// reads out of shape, and install rewrites it in place; snap and sleep keep the short limit.
#[test]
fn a_drifted_wake_entry_is_out_of_shape_and_rewritten_in_place() {
    let (_d, p) = tmp();
    let wake = "/bin/cort hook-wake --harness claude-code";
    let file = |timeout: u64| {
        let root = json!({"hooks": {"SessionStart": [
            {"hooks": [{"type": "command", "command": "first hook", "timeout": 5}]},
            {"hooks": [{"type": "command", "command": wake, "timeout": timeout}]},
        ]}});
        format!("{}\n", serde_json::to_string_pretty(&root).unwrap())
    };
    fs::write(&p, file(5)).unwrap();
    let in_shape = || cort::settings::entry_shape_ok("claude-code", &p, HookEvent::Wake, wake);
    assert!(!in_shape());
    assert_eq!(
        install_hook(&p, wake, HookEvent::Wake).unwrap().change,
        Change::Updated
    );
    assert_eq!(fs::read_to_string(&p).unwrap(), file(15));
    assert!(in_shape());
    // A matcher on a group that holds only wake is dropped, as for recall.
    let mut value = read(&p);
    value["hooks"]["SessionStart"][1]["matcher"] = json!("startup");
    fs::write(&p, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    assert!(!in_shape());
    assert_eq!(
        install_hook(&p, wake, HookEvent::Wake).unwrap().change,
        Change::Updated
    );
    assert!(in_shape());
    for (event, sub) in [
        (HookEvent::Snap, "hook-snap"),
        (HookEvent::Sleep, "hook-sleep"),
        (HookEvent::Continue, "hook-continue"),
    ] {
        let command = format!("/bin/cort {sub} --harness claude-code");
        install_hook(&p, &command, event).unwrap();
        assert!(cort::settings::entry_shape_ok(
            "claude-code",
            &p,
            event,
            &command
        ));
        assert_eq!(read(&p)["hooks"][event.name()][0]["hooks"][0]["timeout"], 5);
    }
}

/// #40: the entry wakes an idle session only as `asyncRewake`, and only a manual compact may fire
/// it. An entry without either is out of shape and rewritten; somebody else's `PostCompact` hook,
/// such as the trial script this replaces, is left alone by install and uninstall alike.
#[test]
fn the_continue_entry_is_manual_and_async_rewake_and_spares_other_hooks() {
    let (_d, p) = tmp();
    let ours = "/bin/cort hook-continue --harness claude-code";
    let theirs = json!({"matcher": "manual", "hooks": [
        {"type": "command", "command": "$HOME/.claude/hooks/compact-continue.sh",
         "asyncRewake": true, "timeout": 30}]});
    let root = json!({"hooks": {"PostCompact": [theirs]}});
    fs::write(&p, serde_json::to_string_pretty(&root).unwrap()).unwrap();
    install_hook(&p, ours, HookEvent::Continue).unwrap();
    let want = json!({"matcher": "manual", "hooks": [
        {"type": "command", "command": ours, "timeout": 5, "asyncRewake": true}]});
    assert_eq!(read(&p)["hooks"]["PostCompact"], json!([theirs, want]));
    let in_shape = || cort::settings::entry_shape_ok("claude-code", &p, HookEvent::Continue, ours);
    assert!(in_shape());
    for (pointer, bad) in [
        ("/hooks/PostCompact/1/hooks/0/asyncRewake", json!(false)),
        ("/hooks/PostCompact/1/matcher", json!("auto")),
    ] {
        let mut value = read(&p);
        *value.pointer_mut(pointer).unwrap() = bad;
        fs::write(&p, serde_json::to_string_pretty(&value).unwrap()).unwrap();
        assert!(!in_shape(), "{pointer}");
        assert_eq!(
            install_hook(&p, ours, HookEvent::Continue).unwrap().change,
            Change::Updated
        );
        assert_eq!(read(&p)["hooks"]["PostCompact"], json!([theirs, want]));
    }
    remove_hook(&p).unwrap();
    assert_eq!(read(&p)["hooks"]["PostCompact"], json!([theirs]));
}
