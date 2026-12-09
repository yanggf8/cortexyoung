//! The Codex `config.toml` merge, judged against the same shapes `rust/tests/settings.rs` judges
//! the JSON side against: other things already in `hooks.PreToolUse`, and a file the installer must
//! never make unreadable. The predicate under test (`is_ours_for`) is the JSON module's, imported rather
//! than reimplemented -- these tests exist to pin the TOML-specific plumbing around it (the nested
//! array-of-tables navigation, refusal rules, and empty-scaffolding cleanup), not to re-litigate the
//! token-matching rule itself.

use cort::settings::{Change, HookEvent};
use cort::settings_toml::{install_hook, installed_command, installed_entry, remove_hook};
use std::fs;
use std::path::{Path, PathBuf};
use toml_edit::DocumentMut;

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::Builder::new()
        .prefix("cort-settings-toml-")
        .tempdir()
        .unwrap();
    let p = d.path().join("config.toml");
    (d, p)
}

fn read(p: &PathBuf) -> DocumentMut {
    fs::read_to_string(p)
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap()
}

fn cmd_at(doc: &DocumentMut, group: usize, hook: usize) -> String {
    doc["hooks"]["PreToolUse"][group]["hooks"][hook]["command"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Handles both shapes an empty `hooks` can legally have on disk: `[]` (the only way TOML can
/// literally spell "zero of them" -- an array-of-tables with no elements produces no header at all,
/// so it is indistinguishable from absent) and a real array of tables with entries in it.
fn group_hook_count(doc: &DocumentMut, group: usize) -> usize {
    let item = &doc["hooks"]["PreToolUse"][group]["hooks"];
    if let Some(a) = item.as_array_of_tables() {
        a.len()
    } else if let Some(a) = item.as_array() {
        a.len()
    } else {
        0
    }
}

fn group_count(doc: &DocumentMut) -> usize {
    doc["hooks"]["PreToolUse"]
        .as_array_of_tables()
        .unwrap()
        .len()
}

/// A plausible real `config.toml`: an ordinary top-level key, an unrelated hook event
/// (`SessionStart`), and a `PreToolUse` group running something that is not ours.
fn with_existing_hooks(p: &PathBuf) {
    fs::write(
        p,
        r#"
approvals_reviewer = "user"

[[hooks.SessionStart]]
[[hooks.SessionStart.hooks]]
type = "command"
command = "mos hook"

[[hooks.PreToolUse]]
[[hooks.PreToolUse.hooks]]
type = "command"
command = "mos hook"
timeout = 5
"#,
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
    assert_eq!(
        v["hooks"]["PreToolUse"][0]["matcher"].as_str(),
        Some("Bash")
    );
    assert_eq!(cmd_at(&v, 0, 0), "/bin/cort hook-suggest");
    assert_eq!(
        v["hooks"]["PreToolUse"][0]["hooks"][0]["type"].as_str(),
        Some("command")
    );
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
    assert_eq!(group_count(&read(&p)), 1);
}

#[test]
fn every_hook_the_user_already_had_survives() {
    let (_d, p) = tmp();
    with_existing_hooks(&p);
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    let v = read(&p);
    assert_eq!(v["approvals_reviewer"].as_str(), Some("user"));
    assert_eq!(
        v["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str(),
        Some("mos hook")
    );
    assert_eq!(
        group_count(&v),
        2,
        "ours is added beside theirs, not over it"
    );
    assert_eq!(cmd_at(&v, 0, 0), "mos hook");
    assert_eq!(cmd_at(&v, 1, 0), "/bin/cort hook-suggest");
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
    let v = read(&p);
    assert_eq!(group_count(&v), 1);
    assert_eq!(cmd_at(&v, 0, 0), "/home/u/.local/bin/cort hook-suggest");
}

#[test]
fn remove_takes_ours_out_and_leaves_theirs() {
    let (_d, p) = tmp();
    with_existing_hooks(&p);
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    let out = remove_hook(&p).unwrap();
    assert_eq!(out.change, Change::Removed);
    let v = read(&p);
    assert_eq!(group_count(&v), 1);
    assert_eq!(cmd_at(&v, 0, 0), "mos hook");
    assert_eq!(
        v["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str(),
        Some("mos hook")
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
    fs::write(&p, "approvals_reviewer = \"user\"\n").unwrap();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    remove_hook(&p).unwrap();
    let v = read(&p);
    assert!(
        v.get("hooks").is_none(),
        "the key we added is the key we remove: {v}"
    );
    assert_eq!(v["approvals_reviewer"].as_str(), Some("user"));
}

#[test]
fn a_config_file_we_cannot_parse_is_refused_not_overwritten() {
    let (_d, p) = tmp();
    fs::write(&p, "this = [ is not valid toml").unwrap();
    let err = install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap_err();
    assert!(format!("{err}").contains("not valid TOML"), "{err}");
    assert_eq!(
        fs::read_to_string(&p).unwrap(),
        "this = [ is not valid toml"
    );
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

/// The JSON side's real failure mode, reproduced on config.toml: two hand-wired entries in one
/// group, each carrying a field the installer's own shape does not write.
fn with_hand_wired_duplicates(p: &PathBuf) {
    fs::write(
        p,
        r#"
[[hooks.PreToolUse]]
matcher = "Bash"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "$HOME/.cargo/bin/cort hook-suggest 2>/dev/null || true"
timeout = 10
async = true

[[hooks.PreToolUse.hooks]]
type = "command"
command = "$HOME/.cargo/bin/cort hook-suggest 2>/dev/null || true"
timeout = 10
async = true
"#,
    )
    .unwrap();
}

#[test]
fn a_command_with_a_redirection_suffix_is_still_ours() {
    let (_d, p) = tmp();
    with_hand_wired_duplicates(&p);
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
    assert_eq!(group_hook_count(&v, 0), 1, "two copies fire the hook twice");
    assert_eq!(cmd_at(&v, 0, 0), "/home/u/.cargo/bin/cort hook-suggest");
    assert_eq!(group_count(&v), 1);
}

#[test]
fn the_surviving_entry_keeps_no_hand_typed_field() {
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
    assert!(
        entry.get("async").is_none(),
        "stale field survived: {entry}"
    );
    assert_eq!(entry["type"].as_str(), Some("command"));
    assert_eq!(entry["timeout"].as_integer(), Some(5));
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
        &p,
        r#"
[[hooks.PreToolUse]]
matcher = "Bash"

[[hooks.PreToolUse]]
matcher = "Bash"
[[hooks.PreToolUse.hooks]]
type = "command"
command = "/bin/cort hook-suggest"
"#,
    )
    .unwrap();
    // A `continue`-worthy group (no `hooks` array) must not end the scan before the real entry.
    assert_eq!(
        installed_command(&p, HookEvent::Suggest).unwrap(),
        "/bin/cort hook-suggest"
    );
}

#[test]
fn a_command_merely_mentioning_the_word_is_not_ours() {
    let (_d, p) = tmp();
    fs::write(
        &p,
        r#"
[[hooks.PreToolUse]]
[[hooks.PreToolUse.hooks]]
type = "command"
command = "echo hook-suggest >> /tmp/log"
"#,
    )
    .unwrap();
    assert!(installed_command(&p, HookEvent::Suggest).is_none());
    remove_hook(&p).unwrap();
    let v = read(&p);
    assert_eq!(
        cmd_at(&v, 0, 0),
        "echo hook-suggest >> /tmp/log",
        "somebody else's hook was removed"
    );
}

#[test]
fn a_third_party_binary_named_hook_suggest_is_not_ours() {
    let (_d, p) = tmp();
    fs::write(
        &p,
        r#"
[[hooks.PreToolUse]]
matcher = "Bash"
[[hooks.PreToolUse.hooks]]
command = "/opt/vendor/bin/hook-suggest --daemon"
timeout = 30
"#,
    )
    .unwrap();
    assert!(
        installed_command(&p, HookEvent::Suggest).is_none(),
        "claimed a vendor binary"
    );

    install_hook(&p, "/x/cort hook-suggest", HookEvent::Suggest).unwrap();
    let v = read(&p);
    let all: Vec<String> = (0..group_count(&v))
        .flat_map(|g| (0..group_hook_count(&v, g)).map(move |h| (g, h)))
        .map(|(g, h)| cmd_at(&v, g, h))
        .collect();
    assert!(
        all.iter()
            .any(|c| c == "/opt/vendor/bin/hook-suggest --daemon"),
        "the vendor's hook was rewritten: {v}"
    );
    assert!(
        all.iter().any(|c| c == "/x/cort hook-suggest"),
        "ours was not added: {v}"
    );

    remove_hook(&p).unwrap();
    let v = read(&p);
    assert_eq!(
        cmd_at(&v, 0, 0),
        "/opt/vendor/bin/hook-suggest --daemon",
        "the vendor's hook was deleted by our uninstall: {v}"
    );
}

#[test]
fn a_hooks_key_of_the_wrong_type_is_refused_not_replaced() {
    let (_d, p) = tmp();
    let before = "hooks = \"oops-user-data\"\napprovals_reviewer = \"user\"\n";
    fs::write(&p, before).unwrap();
    let err = install_hook(&p, "/x/cort hook-suggest", HookEvent::Suggest).unwrap_err();
    assert!(format!("{err}").contains("not a table"), "{err}");
    assert_eq!(fs::read_to_string(&p).unwrap(), before);
}

#[test]
fn a_pretooluse_of_the_wrong_type_is_refused_not_replaced() {
    let (_d, p) = tmp();
    let before = "[hooks]\nPreToolUse = \"not an array\"\n";
    fs::write(&p, before).unwrap();
    let err = install_hook(&p, "/x/cort hook-suggest", HookEvent::Suggest).unwrap_err();
    assert!(format!("{err}").contains("not an array of tables"), "{err}");
    assert_eq!(fs::read_to_string(&p).unwrap(), before);
}

#[test]
fn the_users_own_empty_group_survives_a_collapse() {
    let (_d, p) = tmp();
    fs::write(
        &p,
        r#"
[[hooks.PreToolUse]]
matcher = "Read"
hooks = []

[[hooks.PreToolUse]]
matcher = "Bash"
[[hooks.PreToolUse.hooks]]
command = "/a/cort hook-suggest || true"

[[hooks.PreToolUse]]
matcher = "Bash"
[[hooks.PreToolUse.hooks]]
command = "/a/cort hook-suggest || true"
"#,
    )
    .unwrap();
    install_hook(&p, "/x/cort hook-suggest", HookEvent::Suggest).unwrap();
    let v = read(&p);
    assert_eq!(
        group_count(&v),
        2,
        "expected the Read group plus one of ours"
    );
    assert_eq!(
        v["hooks"]["PreToolUse"][0]["matcher"].as_str(),
        Some("Read")
    );
    assert_eq!(group_hook_count(&v, 0), 0);
}

#[test]
fn the_users_own_empty_group_survives_a_remove() {
    let (_d, p) = tmp();
    fs::write(
        &p,
        r#"
[[hooks.PreToolUse]]
matcher = "Read"
hooks = []

[[hooks.PreToolUse]]
matcher = "Bash"
[[hooks.PreToolUse.hooks]]
command = "/a/cort hook-suggest"
"#,
    )
    .unwrap();
    remove_hook(&p).unwrap();
    let v = read(&p);
    assert_eq!(
        group_count(&v),
        1,
        "the user's empty group went with ours: {v}"
    );
    assert_eq!(
        v["hooks"]["PreToolUse"][0]["matcher"].as_str(),
        Some("Read")
    );
}

// --- Codex's trust gate -------------------------------------------------------------------------
//
// Wiring is only half of it on this side: Codex will not run a hook it has not been shown once, and
// an unreviewed entry sits in config.toml firing nothing. `--check` called that state `wired` until
// 2026-09-02, on a machine where the hook had never run. These pin the reading of the
// `[hooks.state]` table Codex writes when a hook is reviewed; they do not pretend to validate the
// hash, which only Codex can recompute.

/// The `[hooks.state]` key Codex writes: the config file's own path, then the event, then the
/// position of the entry inside `hooks.PreToolUse`.
fn trust_block(path: &str, group: usize, hook: usize) -> String {
    format!(
        "\n[hooks.state.\"{path}:pre_tool_use:{group}:{hook}\"]\ntrusted_hash = \"sha256:deadbeef\"\n"
    )
}

fn append(p: &PathBuf, s: &str) {
    let mut cur = fs::read_to_string(p).unwrap();
    cur.push_str(s);
    fs::write(p, cur).unwrap();
}

#[test]
fn a_wired_entry_with_no_state_table_reads_as_untrusted() {
    let (_d, p) = tmp();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    let (command, trusted) = installed_entry(&p, HookEvent::Suggest).unwrap();
    assert_eq!(command, "/bin/cort hook-suggest");
    assert!(!trusted, "no [hooks.state] at all cannot read as trusted");
}

#[test]
fn a_trusted_hash_at_our_position_reads_as_trusted() {
    let (_d, p) = tmp();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    append(&p, &trust_block(&p.to_string_lossy(), 0, 0));
    assert!(installed_entry(&p, HookEvent::Suggest).unwrap().1);
}

/// The path half of the key is deliberately compared only down to the file's own basename: a
/// trust entry written against a symlinked or `CODEX_HOME`-relative spelling of *this same file*
/// still counts. Anchoring recognition to two processes agreeing on how to write a full path is
/// the mistake §7/§9 already paid for once on the command line.
#[test]
fn a_different_spelling_of_the_same_basename_still_counts() {
    let (_d, p) = tmp();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    append(&p, &trust_block("/some/other/spelling/config.toml", 0, 0));
    assert!(installed_entry(&p, HookEvent::Suggest).unwrap().1);
}

/// But another hook-bearing file's trust row must not vouch for ours. Codex keys `hooks.state`
/// rows for `~/.codex/hooks.json` too (the external-agent import-sync copy, 2026-09-29), and a
/// bare `:pre_tool_use:0:0` tail matches `hooks.json:pre_tool_use:0:0` exactly as it matches
/// `config.toml:pre_tool_use:0:0` — a trust decision Codex gave to a different file's entry read
/// as trust for ours. The basename in the suffix is what keeps the two apart.
#[test]
fn a_hooks_json_trust_row_no_longer_vouches_for_config_toml() {
    let (_d, p) = tmp();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    append(&p, &trust_block("/Users/x/.codex/hooks.json", 0, 0));
    assert!(
        !installed_entry(&p, HookEvent::Suggest).unwrap().1,
        "another file's trust row read as ours"
    );
}

/// Position is compared, though: trust granted to somebody else's entry is not ours. `0:0` must
/// also not read as a suffix of `10:0`.
#[test]
fn a_trusted_hash_at_a_different_position_does_not_count() {
    let (_d, p) = tmp();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    let path = p.to_string_lossy().to_string();
    append(&p, &trust_block(&path, 1, 0));
    append(&p, &trust_block(&path, 10, 0));
    assert!(!installed_entry(&p, HookEvent::Suggest).unwrap().1);
}

/// An empty `trusted_hash` is not a trust decision, and neither is a state entry without one.
#[test]
fn a_state_entry_without_a_hash_does_not_count() {
    let (_d, p) = tmp();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    let path = p.to_string_lossy().to_string();
    append(
        &p,
        &format!("\n[hooks.state.\"{path}:pre_tool_use:0:0\"]\ntrusted_hash = \"\"\n"),
    );
    assert!(!installed_entry(&p, HookEvent::Suggest).unwrap().1);
}

/// The trust table is Codex's, and a reinstall must leave it exactly where it was -- otherwise
/// every redeploy silently un-trusts the hook it just wired. Both paths matter: the no-op reinstall
/// and the one that actually rewrites the command.
#[test]
fn install_preserves_a_trust_table_it_did_not_write() {
    let (_d, p) = tmp();
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    append(&p, &trust_block(&p.to_string_lossy(), 0, 0));

    assert_eq!(
        install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest)
            .unwrap()
            .change,
        Change::AlreadyPresent
    );
    assert!(
        installed_entry(&p, HookEvent::Suggest).unwrap().1,
        "no-op reinstall dropped it"
    );

    assert_eq!(
        install_hook(&p, "/other/cort hook-suggest", HookEvent::Suggest)
            .unwrap()
            .change,
        Change::Updated
    );
    assert!(
        installed_entry(&p, HookEvent::Suggest).unwrap().1,
        "rewriting the command dropped it"
    );
}

/// `installed_command` is the same scan with the trust half discarded; it must not start
/// disagreeing with `installed_entry` about what is wired.
#[test]
fn installed_command_still_agrees_with_installed_entry() {
    let (_d, p) = tmp();
    assert_eq!(installed_command(&p, HookEvent::Suggest), None);
    assert!(installed_entry(&p, HookEvent::Suggest).is_none());
    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    assert_eq!(
        installed_command(&p, HookEvent::Suggest).unwrap(),
        installed_entry(&p, HookEvent::Suggest).unwrap().0
    );
}

// --- Two events in one flat array ---------------------------------------------------------------
//
// Kimi keeps every hook in a single top-level `[[hooks]]` list, so both of ours are neighbours
// there and only the command line says which is which. Everything below exists because installing
// one must not disturb the other -- on the JSON and Codex sides the event key separates them for
// free, and here nothing does.

fn kimi_tmp() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::Builder::new()
        .prefix("cort-settings-kimi-")
        .tempdir()
        .unwrap();
    let p = d.path().join("config.toml");
    (d, p)
}

fn kimi_entries(p: &PathBuf) -> Vec<(String, String)> {
    let doc = fs::read_to_string(p)
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    let Some(list) = doc
        .as_table()
        .get("hooks")
        .and_then(|h| h.as_array_of_tables())
    else {
        return Vec::new();
    };
    list.iter()
        .map(|t| {
            (
                t.get("event")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                t.get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            )
        })
        .collect()
}

#[test]
fn installing_the_refresh_hook_does_not_disturb_the_suggest_hook() {
    let (_d, p) = kimi_tmp();
    cort::settings_kimi::install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    cort::settings_kimi::install_hook(&p, "/bin/cort hook-refresh", HookEvent::Refresh).unwrap();
    let recall = "/bin/cort hook-recall --harness kimi-code";
    cort::settings_kimi::install_hook(&p, recall, HookEvent::Recall).unwrap();
    assert_eq!(
        cort::settings_kimi::install_hook(&p, recall, HookEvent::Recall)
            .unwrap()
            .change,
        Change::AlreadyPresent
    );
    assert_eq!(
        cort::settings_kimi::installed_command(&p, HookEvent::Recall).as_deref(),
        Some(recall)
    );
    assert!(cort::settings_kimi::entry_shape_ok(
        &p,
        HookEvent::Recall,
        recall
    ));
    let doc = fs::read_to_string(&p)
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    let entry = doc["hooks"]
        .as_array_of_tables()
        .unwrap()
        .iter()
        .find(|e| e.get("command").and_then(|v| v.as_str()) == Some(recall))
        .unwrap();
    assert_eq!(
        entry.get("event").and_then(|v| v.as_str()),
        Some("UserPromptSubmit")
    );
    assert!(entry.get("matcher").is_none());

    let entries = kimi_entries(&p);
    assert_eq!(entries.len(), 3, "one entry per event, got {entries:?}");
    assert!(entries.contains(&(
        "PreToolUse".to_string(),
        "/bin/cort hook-suggest".to_string()
    )));
    assert!(entries.contains(&(
        "PostToolUse".to_string(),
        "/bin/cort hook-refresh".to_string()
    )));

    // And a redeploy of either converges rather than piling up or rewriting the other.
    assert_eq!(
        cort::settings_kimi::install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest)
            .unwrap()
            .change,
        Change::AlreadyPresent
    );
    assert_eq!(kimi_entries(&p).len(), 3);
}

#[test]
fn a_moved_binary_updates_each_event_in_place() {
    let (_d, p) = kimi_tmp();
    cort::settings_kimi::install_hook(&p, "/old/cort hook-suggest", HookEvent::Suggest).unwrap();
    cort::settings_kimi::install_hook(&p, "/old/cort hook-refresh", HookEvent::Refresh).unwrap();
    cort::settings_kimi::install_hook(&p, "/new/cort hook-refresh", HookEvent::Refresh).unwrap();

    let entries = kimi_entries(&p);
    assert_eq!(
        entries.len(),
        2,
        "updating must not add a third: {entries:?}"
    );
    assert!(entries.contains(&(
        "PreToolUse".to_string(),
        "/old/cort hook-suggest".to_string()
    )));
    assert!(entries.contains(&(
        "PostToolUse".to_string(),
        "/new/cort hook-refresh".to_string()
    )));
}

/// Uninstalling is one act: `--remove` takes both out, and leaves everyone else's entries alone.
#[test]
fn remove_takes_both_events_and_nothing_else() {
    let (_d, p) = kimi_tmp();
    fs::write(
        &p,
        "[[hooks]]\nevent = \"PreToolUse\"\ncommand = \"/opt/theirs/gate.js\"\ntimeout = 15\n",
    )
    .unwrap();
    cort::settings_kimi::install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    cort::settings_kimi::install_hook(&p, "/bin/cort hook-refresh", HookEvent::Refresh).unwrap();
    assert_eq!(kimi_entries(&p).len(), 3);

    assert_eq!(
        cort::settings_kimi::remove_hook(&p).unwrap().change,
        Change::Removed
    );
    let left = kimi_entries(&p);
    assert_eq!(left.len(), 1, "only theirs survives: {left:?}");
    assert_eq!(left[0].1, "/opt/theirs/gate.js");
}

/// The two commands are told apart by their subcommand token, not by position or by the event
/// field an entry happens to carry -- an entry with the wrong event but our refresh command is
/// still ours to update.
#[test]
fn the_subcommand_is_what_identifies_which_of_ours_an_entry_is() {
    let (_d, p) = kimi_tmp();
    cort::settings_kimi::install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    assert_eq!(
        cort::settings_kimi::installed_command(&p, HookEvent::Refresh),
        None,
        "the suggest entry must not answer for the refresh one"
    );
    assert_eq!(
        cort::settings_kimi::installed_command(&p, HookEvent::Suggest).unwrap(),
        "/bin/cort hook-suggest"
    );
}

/// The file we write into is fenced by somebody else's comments, and one of them ends up decorating
/// our entry. Removing the entry must give it back, not take it along.
///
/// Reproduced on 2026-09-03 on this machine's real `~/.kimi-code/config.toml`: install kept both
/// `kimi-plugin-cc-managed` markers, remove left one -- and their uninstaller looks for the pair.
/// The whole round trip is asserted byte for byte, because "the marker is still somewhere" is not
/// the promise; the promise is that a file we touched and then let go of is the file we found.
#[test]
fn an_install_and_remove_cycle_returns_the_file_exactly_as_it_was() {
    let (_d, p) = kimi_tmp();
    let original = "model = \"k3\"\n\n\
                    # === BEGIN kimi-plugin-cc-managed:claude-code (v1.9.13) ===\n\
                    # DO NOT EDIT — managed by /kimi:setup.\n\
                    [[hooks]]\n\
                    event = \"PreToolUse\"\n\
                    command = \"node /plugin/approval-hook.js\"\n\
                    timeout = 15\n\
                    # === END kimi-plugin-cc-managed:claude-code ===\n";
    fs::write(&p, original).unwrap();

    cort::settings_kimi::install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    cort::settings_kimi::install_hook(&p, "/bin/cort hook-refresh", HookEvent::Refresh).unwrap();
    cort::settings_kimi::install_hook(
        &p,
        "/bin/cort hook-recall --harness kimi-code",
        HookEvent::Recall,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&p)
            .unwrap()
            .matches("cc-managed")
            .count(),
        2,
        "installing must not disturb the fence either"
    );

    cort::settings_kimi::remove_hook(&p).unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), original);

    // And repeatedly, because a cycle that grows the file by a line is the same bug slowed down.
    for _ in 0..3 {
        cort::settings_kimi::install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest)
            .unwrap();
        cort::settings_kimi::remove_hook(&p).unwrap();
    }
    assert_eq!(fs::read_to_string(&p).unwrap(), original);
}

/// A redeploy repairs a stale matcher, and an unchanged command is not a licence to leave it.
///
/// `is_canonical` only ever sees the hook entry, and the matcher lives on the group above it, so
/// an entry whose command was already current reported `already_present` and the matcher was never
/// looked at. That is how the Codex hook stayed matched on `Bash` -- a tool Codex does not have --
/// across every reinstall: wired, trusted, green in `--check`, dead. It is the same rule the skill
/// deploy already enforces ("a hash match must not excuse the shape", `tests/install-smoke.sh`
/// Test 17), which this module never had.
#[test]
fn a_redeploy_repairs_a_stale_matcher_even_when_the_command_is_unchanged() {
    let (_d, p) = tmp();
    fs::write(
        &p,
        "[[hooks.PreToolUse]]\n\
         matcher = \"StaleFromAnOlderInstall\"\n\n\
         [[hooks.PreToolUse.hooks]]\n\
         type = \"command\"\n\
         command = \"/bin/cort hook-suggest\"\n\
         timeout = 5\n",
    )
    .unwrap();

    let out = install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    assert_eq!(
        out.change,
        Change::Updated,
        "an unchanged command must not report already_present while the matcher is stale"
    );
    let v = read(&p);
    assert_eq!(
        v["hooks"]["PreToolUse"][0]["matcher"].as_str(),
        Some("Bash")
    );
    assert_eq!(group_count(&v), 1, "repaired in place, not added beside");

    // Converged: the next run has nothing left to do.
    assert_eq!(
        install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest)
            .unwrap()
            .change,
        Change::AlreadyPresent
    );
}

/// A matcher on a group we share is somebody else's routing, and we do not re-aim it.
#[test]
fn a_shared_groups_matcher_is_left_alone() {
    let (_d, p) = tmp();
    fs::write(
        &p,
        "[[hooks.PreToolUse]]\n\
         matcher = \"SomebodyElsesMatcher\"\n\n\
         [[hooks.PreToolUse.hooks]]\n\
         type = \"command\"\n\
         command = \"mos hook\"\n\n\
         [[hooks.PreToolUse.hooks]]\n\
         type = \"command\"\n\
         command = \"/bin/cort hook-suggest\"\n\
         timeout = 5\n",
    )
    .unwrap();

    install_hook(&p, "/bin/cort hook-suggest", HookEvent::Suggest).unwrap();
    let v = read(&p);
    assert_eq!(
        v["hooks"]["PreToolUse"][0]["matcher"].as_str(),
        Some("SomebodyElsesMatcher"),
        "rewriting a shared group's matcher would silently re-aim the other owner's hook"
    );
    assert_eq!(
        cmd_at(&v, 0, 0),
        "mos hook",
        "their entry survives untouched"
    );
}

/// Codex's shape check: the matcher lives on the GROUP, which `installed_entry` never inspects —
/// that gap shipped a wired, trusted, green-in-`--check` hook aimed at `Bash`, a tool Codex does
/// not have (settings_toml.rs §12-13 comment). Command-equality alone cannot see the rewrite.
#[test]
fn a_codex_entry_with_our_command_but_a_stale_group_matcher_is_not_in_shape() {
    let (d, path) = tmp();
    let command = "/bin/cort hook-suggest --harness codex";
    install_hook(&path, command, HookEvent::Suggest).unwrap();
    assert!(cort::settings_toml::entry_shape_ok(
        &path,
        HookEvent::Suggest,
        command
    ));
    let on_disk = std::fs::read_to_string(&path).unwrap();
    let rewritten = on_disk.replace("matcher = \"Bash\"", "matcher = \"exec_command\"");
    assert_ne!(on_disk, rewritten, "fixture rewrite must change the file");
    std::fs::write(&path, rewritten).unwrap();
    assert!(
        !cort::settings_toml::entry_shape_ok(&path, HookEvent::Suggest, command),
        "a matcher-only rewrite must fail the shape check"
    );
    assert!(!cort::settings_toml::entry_shape_ok(
        &d.path().join("absent.toml"),
        HookEvent::Suggest,
        command
    ));
}

/// Kimi's flat entry carries the event as a field; the shape check is `is_canonical` made
/// public-shaped: event, matcher, command and timeout must all be what install_hook writes.
#[test]
fn a_kimi_entry_with_our_command_but_a_stale_matcher_is_not_in_shape() {
    let (kd, _kp) = kimi_tmp();
    let d = &kd;
    let path = d.path().join("config.toml");
    let command = "/bin/cort hook-refresh --harness kimi-code";
    cort::settings_kimi::install_hook(&path, command, HookEvent::Refresh).unwrap();
    assert!(cort::settings_kimi::entry_shape_ok(
        &path,
        HookEvent::Refresh,
        command
    ));
    let on_disk = std::fs::read_to_string(&path).unwrap();
    // The refresh matcher is the alternation; rewriting ONLY the alternation leaves the event
    // and command intact — the shape check must still refuse it.
    // The refresh matcher is the edit-tool alternation (matcher_for(Refresh)); rewriting ONLY
    // the alternation leaves the event and command intact — the shape check must refuse it.
    let rewritten = on_disk.replace(
        "matcher = \"Bash|Edit|Write|MultiEdit|NotebookEdit\"",
        "matcher = \"Bash\"",
    );
    assert_ne!(on_disk, rewritten, "fixture rewrite must change the file");
    std::fs::write(&path, rewritten).unwrap();
    assert!(
        !cort::settings_kimi::entry_shape_ok(&path, HookEvent::Refresh, command),
        "a matcher-only rewrite must fail the shape check"
    );
}

#[test]
fn codex_session_start_round_trip_and_shape() {
    let (_dir, codex) = tmp();
    let original = "# user's settings\napprovals_reviewer = \"user\"\n\n# foreign session hook\n[[hooks.SessionStart]]\n[[hooks.SessionStart.hooks]]\ntype = \"command\"\ncommand = \"foreign hook\" # keep this comment\n";
    fs::write(&codex, original).unwrap();
    let command = "/bin/cort hook-recall --harness codex";
    assert_eq!(
        install_hook(&codex, command, HookEvent::Recall)
            .unwrap()
            .change,
        Change::Installed
    );
    let doc = read(&codex);
    assert!(doc["hooks"]["SessionStart"][1].get("matcher").is_none());
    assert_eq!(
        installed_command(&codex, HookEvent::Recall).as_deref(),
        Some(command)
    );
    assert!(cort::settings_toml::entry_shape_ok(
        &codex,
        HookEvent::Recall,
        command
    ));
    let installed = fs::read_to_string(&codex).unwrap();
    assert_eq!(
        install_hook(&codex, command, HookEvent::Recall)
            .unwrap()
            .change,
        Change::AlreadyPresent
    );
    assert_eq!(fs::read_to_string(&codex).unwrap(), installed);
    let drifted = installed.replace("[[hooks.SessionStart]]\n\n[[hooks.SessionStart.hooks]]\ntype = \"command\"\ncommand = \"/bin/cort", "[[hooks.SessionStart]]\nmatcher = \"\"\n\n[[hooks.SessionStart.hooks]]\ntype = \"command\"\ncommand = \"/bin/cort");
    assert_ne!(installed, drifted);
    fs::write(&codex, drifted).unwrap();
    assert!(!cort::settings_toml::entry_shape_ok(
        &codex,
        HookEvent::Recall,
        command
    ));
    assert_eq!(
        install_hook(&codex, command, HookEvent::Recall)
            .unwrap()
            .change,
        Change::Updated
    );
    assert!(cort::settings_toml::entry_shape_ok(
        &codex,
        HookEvent::Recall,
        command
    ));
    assert_eq!(remove_hook(&codex).unwrap().change, Change::Removed);
    assert_eq!(fs::read_to_string(&codex).unwrap(), original);
}

fn timeout_of(entry: &toml_edit::Table) -> Option<i64> {
    entry.get("timeout").and_then(|v| v.as_integer())
}

/// Only recall and wake read a database that cold-starts; every other hook keeps the short limit.
/// Wake shares `SessionStart` with recall, so each entry is found by its own command.
#[test]
fn codex_gives_only_recall_and_wake_the_longer_timeout() {
    let (_d, p) = tmp();
    for &event in cort::settings::events_for("codex") {
        let command = format!("/bin/cort {} --harness codex", event.subcommand());
        install_hook(&p, &command, event).unwrap();
        let doc = read(&p);
        let groups = doc["hooks"][event.name()].as_array_of_tables().unwrap();
        let entry = groups
            .iter()
            .flat_map(|g| g["hooks"].as_array_of_tables().unwrap().iter())
            .find(|h| h.get("command").and_then(|c| c.as_str()) == Some(command.as_str()))
            .unwrap();
        let want = if matches!(event, HookEvent::Recall | HookEvent::Wake) {
            15
        } else {
            5
        };
        assert_eq!(timeout_of(entry), Some(want), "{event:?}");
    }
}

/// On Kimi recall is the `UserPromptSubmit` entry.
#[test]
fn kimi_gives_only_the_recall_entry_the_longer_timeout() {
    let (_d, p) = kimi_tmp();
    for &event in cort::settings::events_for("kimi-code") {
        let command = format!("/bin/cort {} --harness kimi-code", event.subcommand());
        cort::settings_kimi::install_hook(&p, &command, event).unwrap();
        let doc = read(&p);
        let entry = doc["hooks"]
            .as_array_of_tables()
            .unwrap()
            .iter()
            .find(|e| e.get("command").and_then(|v| v.as_str()) == Some(command.as_str()))
            .unwrap();
        let want = if event == HookEvent::Recall { 15 } else { 5 };
        assert_eq!(timeout_of(entry), Some(want), "{event:?}");
    }
}

/// Every machine installed before 2026-11-24 carries a recall entry with the 5 s limit. It is ours,
/// so it is rewritten where it stands: not duplicated, and every other byte -- the entries around
/// it and the comments above it, which belong to somebody else -- stays where it was.
#[test]
fn an_old_five_second_codex_recall_entry_is_rewritten_in_place() {
    let (_d, p) = tmp();
    let file = |timeout: u64| {
        format!(
            "model = \"m\"\n\n\
             # foreign, before\n\
             [[hooks.SessionStart]]\n\
             [[hooks.SessionStart.hooks]]\n\
             type = \"command\"\n\
             command = \"first hook\"\n\
             timeout = 5\n\n\
             # above our group\n\
             [[hooks.SessionStart]]\n\n\
             # above our entry\n\
             [[hooks.SessionStart.hooks]]\n\
             type = \"command\"\n\
             command = \"/bin/cort hook-recall --harness codex\"\n\
             timeout = {timeout}\n\n\
             # foreign, after\n\
             [[hooks.SessionStart]]\n\
             [[hooks.SessionStart.hooks]]\n\
             type = \"command\"\n\
             command = \"last hook\"\n\
             timeout = 5\n\n\
             [other]\n\
             x = 1 # keep\n"
        )
    };
    let command = "/bin/cort hook-recall --harness codex";
    fs::write(&p, file(5)).unwrap();
    let in_shape = || cort::settings_toml::entry_shape_ok(&p, HookEvent::Recall, command);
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
}

/// The install-then-uninstall promise across the upgrade: installed by a binary that wrote 5,
/// updated by one that writes 15, then removed.
#[test]
fn a_codex_install_upgrade_and_remove_returns_the_file_exactly_as_it_was() {
    let (_d, p) = tmp();
    let original = "model = \"m\"\n\n# foreign session hook\n[[hooks.SessionStart]]\n[[hooks.SessionStart.hooks]]\ntype = \"command\"\ncommand = \"foreign hook\" # keep\ntimeout = 30\n\n[other]\nx = 1 # keep\n# the end\n";
    fs::write(&p, original).unwrap();
    let command = "/bin/cort hook-recall --harness codex";
    install_hook(&p, command, HookEvent::Recall).unwrap();
    let installed = fs::read_to_string(&p).unwrap();
    fs::write(&p, installed.replace("timeout = 15", "timeout = 5")).unwrap();
    assert_eq!(
        install_hook(&p, command, HookEvent::Recall).unwrap().change,
        Change::Updated
    );
    assert_eq!(fs::read_to_string(&p).unwrap(), installed);
    remove_hook(&p).unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), original);
}

/// Kimi's twin, with the trap that file adds: `push_after_trailing` puts the plugin's END fence
/// directly above our entry, so a rewrite that takes the entry's own decoration with it takes
/// somebody else's marker too.
#[test]
fn an_old_five_second_kimi_recall_entry_is_rewritten_in_place() {
    let (_d, p) = kimi_tmp();
    let original = "model = \"k3\"\n\n\
                    # === BEGIN kimi-plugin-cc-managed:claude-code (v1.9.13) ===\n\
                    [[hooks]]\n\
                    event = \"PreToolUse\"\n\
                    command = \"node /plugin/approval-hook.js\"\n\
                    timeout = 30\n\
                    # === END kimi-plugin-cc-managed:claude-code ===\n";
    fs::write(&p, original).unwrap();
    let command = "/bin/cort hook-recall --harness kimi-code";
    cort::settings_kimi::install_hook(&p, command, HookEvent::Recall).unwrap();
    let after = "\n# somebody else's, after ours\n\
                 [[hooks]]\n\
                 event = \"PostToolUse\"\n\
                 command = \"their hook\"\n\
                 timeout = 30\n";
    let installed = format!("{}{after}", fs::read_to_string(&p).unwrap());
    fs::write(&p, installed.replace("timeout = 15", "timeout = 5")).unwrap();
    let in_shape = || cort::settings_kimi::entry_shape_ok(&p, HookEvent::Recall, command);
    assert!(!in_shape());
    assert_eq!(
        cort::settings_kimi::install_hook(&p, command, HookEvent::Recall)
            .unwrap()
            .change,
        Change::Updated
    );
    assert_eq!(fs::read_to_string(&p).unwrap(), installed);
    assert!(in_shape());
    assert_eq!(
        kimi_entries(&p)
            .iter()
            .filter(|(_, c)| c.contains("hook-recall"))
            .count(),
        1
    );
}

#[test]
fn a_kimi_install_upgrade_and_remove_returns_the_file_exactly_as_it_was() {
    let (_d, p) = kimi_tmp();
    let original = "model = \"k3\"\n\n\
                    # === BEGIN kimi-plugin-cc-managed:claude-code (v1.9.13) ===\n\
                    [[hooks]]\n\
                    event = \"PreToolUse\"\n\
                    command = \"node /plugin/approval-hook.js\"\n\
                    timeout = 30\n\
                    # === END kimi-plugin-cc-managed:claude-code ===\n";
    fs::write(&p, original).unwrap();
    for &event in cort::settings::events_for("kimi-code") {
        let command = format!("/bin/cort {} --harness kimi-code", event.subcommand());
        cort::settings_kimi::install_hook(&p, &command, event).unwrap();
    }
    let installed = fs::read_to_string(&p).unwrap();
    assert_eq!(installed.matches("timeout = 15").count(), 1);
    fs::write(&p, installed.replace("timeout = 15", "timeout = 5")).unwrap();
    for &event in cort::settings::events_for("kimi-code") {
        let command = format!("/bin/cort {} --harness kimi-code", event.subcommand());
        cort::settings_kimi::install_hook(&p, &command, event).unwrap();
    }
    assert_eq!(fs::read_to_string(&p).unwrap(), installed);
    cort::settings_kimi::remove_hook(&p).unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), original);
}

// --- What surrounds our Kimi entries ------------------------------------------------------------
//
// cort writes no fence of its own: every comment in this file is somebody else's, and the plugin's
// END line is parked in front of our first entry by `push_after_trailing`. Whatever ends up around
// our entries later, removing them must leave exactly the bytes that are not ours, in order.

const KIMI_FENCED: &str = "model = \"k3\"\n\n\
     # === BEGIN kimi-plugin-cc-managed:claude-code (v1.9.13) ===\n\
     # DO NOT EDIT — managed by /kimi:setup.\n\
     [[hooks]]\n\
     event = \"PreToolUse\"\n\
     command = \"node /plugin/approval-hook.js\"\n\
     timeout = 15\n\
     # === END kimi-plugin-cc-managed:claude-code ===\n";
const KIMI_FOREIGN: &str = "\n\
     # === BEGIN kimi-plugin-cc-managed:codex (v1.9.13) ===\n\
     [[hooks]]\n\
     event = \"PreToolUse\"\n\
     command = \"node /plugin/other-hook.js\" # keep\n\
     timeout = 15\n\
     # === END kimi-plugin-cc-managed:codex ===\n";

fn kimi_install(p: &Path, events: &[HookEvent]) {
    for &event in events {
        let command = format!("/bin/cort {} --harness kimi-code", event.subcommand());
        cort::settings_kimi::install_hook(p, &command, event).unwrap();
    }
}

fn append_text(p: &Path, text: &str) {
    let have = fs::read_to_string(p).unwrap();
    fs::write(p, format!("{have}{text}")).unwrap();
}

fn assert_kimi_removed(p: &Path, expected: &str, label: &str) {
    assert_eq!(
        cort::settings_kimi::remove_hook(p).unwrap().change,
        Change::Removed,
        "{label}"
    );
    assert_eq!(fs::read_to_string(p).unwrap(), expected, "{label}");
}

#[test]
fn a_kimi_remove_leaves_what_follows_our_entries_in_its_place() {
    let befores = [
        ("nothing before", ""),
        ("a root key before", "model = \"k3\"\n"),
        ("a foreign entry before", KIMI_FENCED),
        ("only comments before", "# a note\n# and another\n"),
        (
            "a comment with blank lines around it",
            "model = \"k3\"\n\n\n# a note\n\n\n",
        ),
        ("blank lines before", "model = \"k3\"\n\n\n"),
    ];
    let afters = [
        ("nothing after", ""),
        ("a foreign entry after", KIMI_FOREIGN),
        ("a bare foreign entry after", "[[hooks]]\nevent = \"Stop\"\ncommand = \"theirs\"\n"),
        ("a comment after", "\n# their last line\n"),
        (
            "another table after",
            "\n# about thinking\n[thinking]\nmode = \"auto\"\n\n[a.b]\nx = 1\n# the end\n",
        ),
        (
            "a foreign entry and a table after",
            "\n# theirs\n[[hooks]]\nevent = \"Stop\"\ncommand = \"theirs\"\n\n[thinking]\nmode = \"auto\"\n",
        ),
    ];
    let all = cort::settings::events_for("kimi-code");
    for (before_label, before) in befores {
        for (after_label, after) in afters {
            // All of our events, and one of them alone.
            for events in [all, &all[..1]] {
                let label = format!("{before_label}; {after_label}; {} of ours", events.len());
                let (_d, p) = kimi_tmp();
                fs::write(&p, before).unwrap();
                kimi_install(&p, events);
                append_text(&p, after);
                assert_kimi_removed(&p, &format!("{before}{after}"), &label);
            }
        }
    }
}

/// Ours, theirs, ours: each of our entries gives back what it stood behind, where it stood.
#[test]
fn a_kimi_remove_between_foreign_entries_keeps_every_fence_in_order() {
    let (_d, p) = kimi_tmp();
    let last = "\n# === BEGIN third ===\n[[hooks]]\nevent = \"Stop\"\ncommand = \"third\"\n# === END third ===\n";
    fs::write(&p, KIMI_FENCED).unwrap();
    let all = cort::settings::events_for("kimi-code");
    kimi_install(&p, &all[..1]);
    append_text(&p, KIMI_FOREIGN);
    kimi_install(&p, &all[1..]);
    append_text(&p, last);
    assert_kimi_removed(&p, &format!("{KIMI_FENCED}{KIMI_FOREIGN}{last}"), "mixed");
}

/// A file whose hooks stand above other tables: our entry goes after all of it, so neither the
/// plugin's fence nor the comment that ends the file is moved by the install or the remove.
#[test]
fn a_kimi_cycle_with_tables_after_the_hooks_returns_the_file_exactly_as_it_was() {
    let (_d, p) = kimi_tmp();
    let original = format!("{KIMI_FENCED}\n[thinking]\nmode = \"auto\"\n# the end\n");
    fs::write(&p, &original).unwrap();
    kimi_install(&p, cort::settings::events_for("kimi-code"));
    let installed = fs::read_to_string(&p).unwrap();
    assert!(
        installed.starts_with(&original),
        "the install moved somebody else's lines:\n{installed}"
    );
    assert_kimi_removed(&p, &original, "tables after the hooks");
}

/// Comments somebody wrote above, inside and beside our entries are not ours to delete either.
#[test]
fn a_kimi_remove_never_loses_a_comment() {
    let (_d, p) = kimi_tmp();
    let original = "model = \"k3\"\n\
         \n# above ours\n\
         [[hooks]] # on the header\n\
         event = \"PreToolUse\"\n\
         # inside ours\n\
         command = \"/bin/cort hook-suggest --harness kimi-code\" # beside ours\n\
         timeout = 5\n\
         # below ours\n\
         [[hooks]]\nevent = \"Stop\"\ncommand = \"theirs\"\n";
    fs::write(&p, original).unwrap();
    assert_kimi_removed(
        &p,
        "model = \"k3\"\n\
         \n# above ours\n\
         # on the header\n\
         # inside ours\n\
         # beside ours\n\
         # below ours\n\
         [[hooks]]\nevent = \"Stop\"\ncommand = \"theirs\"\n",
        "comments",
    );
}

/// Codex wires wake as a second `SessionStart` group beside recall: all five events install,
/// reinstall changes nothing, trust is looked up under `session_start` at wake's own group index,
/// and install-then-uninstall hands the file back byte for byte (comments and the user's own
/// groups included).
#[test]
fn codex_wake_is_a_second_session_start_group_and_round_trips_byte_for_byte() {
    let (_d, p) = tmp();
    with_existing_hooks(&p);
    let mut body = fs::read_to_string(&p).unwrap();
    body.push_str("\n# a comment that belongs to the user\n");
    fs::write(&p, &body).unwrap();
    let before = fs::read(&p).unwrap();
    let events = cort::settings::events_for("codex");
    assert_eq!(events.len(), 5);
    for &event in events {
        let command = format!("/bin/cort {} --harness codex", event.subcommand());
        install_hook(&p, &command, event).unwrap();
        assert!(cort::settings_toml::entry_shape_ok(&p, event, &command));
    }
    let installed = fs::read(&p).unwrap();
    for &event in events {
        let command = format!("/bin/cort {} --harness codex", event.subcommand());
        assert_eq!(
            install_hook(&p, &command, event).unwrap().change,
            Change::AlreadyPresent
        );
    }
    assert_eq!(fs::read(&p).unwrap(), installed);
    let doc = read(&p);
    let session = doc["hooks"]["SessionStart"].as_array_of_tables().unwrap();
    assert_eq!(session.len(), 3, "the user's group, recall's, wake's");
    let wake_group = 2;
    assert_eq!(
        doc["hooks"]["SessionStart"][wake_group]["hooks"][0]["command"].as_str(),
        Some("/bin/cort hook-wake --harness codex")
    );
    assert!(doc["hooks"]["SessionStart"][wake_group]
        .get("matcher")
        .is_none());
    assert_eq!(
        doc["hooks"]["SessionStart"][wake_group]["hooks"][0]["timeout"].as_integer(),
        Some(15)
    );
    // Snap and sleep are not wired for Codex.
    assert!(install_hook(&p, "/bin/cort hook-snap --harness codex", HookEvent::Snap).is_err());
    assert!(install_hook(&p, "/bin/cort hook-sleep --harness codex", HookEvent::Sleep).is_err());
    // Uninstall hands the file back byte for byte, the user's comment included.
    remove_hook(&p).unwrap();
    assert_eq!(fs::read(&p).unwrap(), before);
    // Reinstalled, trust is judged per entry position: wake is trusted only once its own row
    // exists, and that row does not vouch for recall.
    for &event in events {
        let command = format!("/bin/cort {} --harness codex", event.subcommand());
        install_hook(&p, &command, event).unwrap();
    }
    assert_eq!(
        installed_entry(&p, HookEvent::Wake).map(|(_, t)| t),
        Some(false)
    );
    append(
        &p,
        &trust_block("config.toml", wake_group, 0).replace("pre_tool_use", "session_start"),
    );
    assert_eq!(
        installed_entry(&p, HookEvent::Wake).map(|(_, t)| t),
        Some(true)
    );
    assert_eq!(
        installed_entry(&p, HookEvent::Recall).map(|(_, t)| t),
        Some(false),
        "wake's trust row does not vouch for recall"
    );
}

/// Codex wires the prompt reminder as a `UserPromptSubmit` group with no matcher key (it fired
/// matcherless in the 2026-12-09 probe) and the short timeout; five events install, and
/// install-then-uninstall hands the file back byte for byte, other owners' comments included.
#[test]
fn codex_remind_is_a_matcherless_user_prompt_submit_group_and_round_trips_byte_for_byte() {
    let (_d, p) = tmp();
    let original = "model = \"m\"\n\n# foreign prompt hook\n[[hooks.UserPromptSubmit]]\n[[hooks.UserPromptSubmit.hooks]]\ntype = \"command\"\ncommand = \"foreign prompt\" # keep\ntimeout = 30\n\n[other]\nx = 1 # keep\n# the end\n";
    fs::write(&p, original).unwrap();
    let events = cort::settings::events_for("codex");
    assert_eq!(events.len(), 5);
    assert!(events.contains(&HookEvent::Remind));
    for &event in events {
        let command = format!("/bin/cort {} --harness codex", event.subcommand());
        install_hook(&p, &command, event).unwrap();
    }
    let doc = read(&p);
    let groups = doc["hooks"]["UserPromptSubmit"]
        .as_array_of_tables()
        .unwrap();
    assert_eq!(groups.len(), 2, "the user's group and ours");
    let ours = &groups.get(1).unwrap();
    assert!(ours.get("matcher").is_none(), "no matcher key");
    let hook = ours["hooks"].as_array_of_tables().unwrap().get(0).unwrap();
    assert!(hook["command"]
        .as_str()
        .unwrap()
        .ends_with("hook-remind --harness codex"));
    assert_eq!(timeout_of(hook), Some(5));
    // Trust: only a row under `user_prompt_submit` at our own group index counts.
    let before_trust = installed_entry(&p, HookEvent::Remind).unwrap();
    assert!(!before_trust.1, "no state row, not trusted");
    append(
        &p,
        &trust_block("config.toml", 0, 0).replace("pre_tool_use", "user_prompt_submit"),
    );
    assert!(
        !installed_entry(&p, HookEvent::Remind).unwrap().1,
        "a row at the user's group index does not vouch for ours"
    );
    append(
        &p,
        &trust_block("config.toml", 1, 0).replace("pre_tool_use", "session_start"),
    );
    assert!(
        !installed_entry(&p, HookEvent::Remind).unwrap().1,
        "a session_start row at our index is the wrong event"
    );
    append(
        &p,
        &trust_block("config.toml", 1, 0).replace("pre_tool_use", "user_prompt_submit"),
    );
    assert!(installed_entry(&p, HookEvent::Remind).unwrap().1);
    // Snap and sleep remain refused for Codex.
    assert!(install_hook(&p, "/bin/cort hook-snap --harness codex", HookEvent::Snap).is_err());
    assert!(install_hook(&p, "/bin/cort hook-sleep --harness codex", HookEvent::Sleep).is_err());
}

#[test]
fn codex_remind_install_then_uninstall_returns_the_file_byte_for_byte() {
    let (_d, p) = tmp();
    let original = "model = \"m\"\n\n# foreign prompt hook\n[[hooks.UserPromptSubmit]]\n[[hooks.UserPromptSubmit.hooks]]\ntype = \"command\"\ncommand = \"foreign prompt\" # keep\ntimeout = 30\n\n[other]\nx = 1 # keep\n# the end\n";
    fs::write(&p, original).unwrap();
    for &event in cort::settings::events_for("codex") {
        let command = format!("/bin/cort {} --harness codex", event.subcommand());
        install_hook(&p, &command, event).unwrap();
    }
    assert_ne!(fs::read_to_string(&p).unwrap(), original);
    remove_hook(&p).unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), original);
}
