//! `cort hook-remind`: the `UserPromptSubmit` entry of Claude Code and Codex. It reads
//! only the local snapshot and the session's shown set -- no memory config, no network -- and is silent on every failure.

use cort::remind::{parse_event, ReminderEvent};
use cort::remind_snapshot::{write_snapshot, Snapshot};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DAY: i128 = 86_400_000_000_000;

fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
}

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("cort-hook-remind-")
        .tempdir()
        .unwrap()
}

fn git_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir(&repo).unwrap();
    assert!(Command::new("git")
        .arg("init")
        .arg(&repo)
        .output()
        .unwrap()
        .status
        .success());
    assert!(Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://example.com/team/project.git"
        ])
        .current_dir(&repo)
        .output()
        .unwrap()
        .status
        .success());
    repo
}

fn overdue_add(due_at: i128) -> ReminderEvent {
    parse_event(&format!(
        r#"{{"id":"a614d4e7aaaa","kind":"add","text":"Reboot the NUC","on":"2026-11-10","utc_offset":"+00:00","due_at":"{due_at}","lead":1,"recorded_at":"1"}}"#
    ))
    .unwrap()
}

/// Write a snapshot for the repo's project under `data`; `read_at` in ns.
fn seed(data: &Path, repo: &Path, read_at: i128, events: Vec<ReminderEvent>) {
    let project = cort::memory_store::session_project_ids(repo).unwrap().0;
    assert!(write_snapshot(data, &Snapshot::new(&project, read_at, events)).unwrap());
}

fn run(root: &Path, stdin: &str) -> std::process::Output {
    run_as(root, stdin, "claude-code")
}

fn run_as(root: &Path, stdin: &str, harness: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cort"))
        .args(["hook-remind", "--harness", harness])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", root)
        .env("CORT_MEMORY_DIR", root.join("data"))
        .env("CORT_CACHE_DIR", root.join("cache"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude"))
        .env("CORT_MACHINE_ID", "self")
        .envs(std::env::var_os("TZ").map(|tz| ("TZ", tz)))
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    let _ = pipe.write_all(stdin.as_bytes());
    drop(pipe);
    child.wait_with_output().unwrap()
}

fn payload(repo: &Path, session: &str) -> String {
    json!({"hook_event_name":"UserPromptSubmit","session_id":session,"cwd":repo}).to_string()
}

fn outcomes(root: &Path) -> Vec<Value> {
    let db = rusqlite::Connection::open(root.join("cache/usage.db")).unwrap();
    let mut stmt = db
        .prepare(
            "SELECT args_summary FROM command_log WHERE command = 'hook-remind' ORDER BY rowid",
        )
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
        .collect()
}

#[test]
fn hook_remind_shows_once_then_silent() {
    let root = temp();
    let repo = git_repo(root.path());
    let data = root.path().join("data");
    seed(
        &data,
        &repo,
        now_ns(),
        vec![overdue_add(now_ns() - 2 * DAY)],
    );
    assert!(
        !data.join("turso-memory.json").exists(),
        "the hook must need no memory config"
    );

    let first = run(root.path(), &payload(&repo, "s1"));
    assert_eq!(first.status.code(), Some(0));
    let out: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(
        out["hookSpecificOutput"]["hookEventName"],
        "UserPromptSubmit"
    );
    let text = out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(text.contains("a614d4e7"), "{text}");
    assert!(text.contains("Reboot the NUC"), "{text}");

    let second = run(root.path(), &payload(&repo, "s1"));
    assert_eq!(second.status.code(), Some(0));
    assert!(second.stdout.is_empty(), "{:?}", second.stdout);

    // Another session has its own shown set.
    let other = run(root.path(), &payload(&repo, "s2"));
    assert!(!other.stdout.is_empty());

    let rows = outcomes(root.path());
    assert_eq!(rows[0]["hook"], "shown");
    assert_eq!(rows[0]["reminders_shown"], 1);
    assert_eq!(rows[1]["hook"], "none");
}

#[test]
fn hook_remind_stale_snapshot_line_once() {
    let root = temp();
    let repo = git_repo(root.path());
    let data = root.path().join("data");
    seed(
        &data,
        &repo,
        now_ns() - 4 * DAY,
        vec![overdue_add(now_ns() - 6 * DAY)],
    );
    let first = run(root.path(), &payload(&repo, "s1"));
    assert_eq!(first.status.code(), Some(0));
    let out: Value = serde_json::from_slice(&first.stdout).unwrap();
    let text = out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        text.starts_with("cort reminders: the local snapshot is from "),
        "{text}"
    );
    assert!(!text.contains("a614d4e7"), "no reminder lines: {text}");
    let second = run(root.path(), &payload(&repo, "s1"));
    assert!(second.stdout.is_empty());
    let rows = outcomes(root.path());
    assert_eq!(rows[0]["hook"], "stale_snapshot");
}

#[test]
fn hook_remind_no_snapshot_silent() {
    let root = temp();
    let repo = git_repo(root.path());
    let out = run(root.path(), &payload(&repo, "s1"));
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert_eq!(outcomes(root.path())[0]["hook"], "no_snapshot");
}

#[test]
fn hook_remind_missing_session_and_no_project_are_silent() {
    let root = temp();
    let repo = git_repo(root.path());
    let no_session = run(
        root.path(),
        &json!({"hook_event_name":"UserPromptSubmit","cwd":repo}).to_string(),
    );
    assert_eq!(no_session.status.code(), Some(0));
    assert!(no_session.stdout.is_empty());
    let bare = root.path().join("bare");
    fs::create_dir(&bare).unwrap();
    let no_project = run(root.path(), &payload(&bare, "s1"));
    assert_eq!(no_project.status.code(), Some(0));
    assert!(no_project.stdout.is_empty());
    let rows = outcomes(root.path());
    assert_eq!(rows[0]["hook"], "missing_session_id");
    assert_eq!(rows[1]["hook"], "no_project");
}

#[test]
fn hook_remind_bad_stdin_exit_0() {
    let root = temp();
    for stdin in ["", "not json", "[1,2]", "{\"cwd\":3}"] {
        let out = run(root.path(), stdin);
        assert_eq!(out.status.code(), Some(0), "stdin {stdin:?}");
        assert!(out.stdout.is_empty(), "stdin {stdin:?}");
    }
}

/// The `UserPromptSubmit` payload Codex was intercepted sending on 2026-12-09 (spec "Stage 2:
/// Codex"): same envelope out, and the usage row names the harness that ran.
#[test]
fn hook_remind_answers_the_intercepted_codex_payload() {
    let root = temp();
    let repo = git_repo(root.path());
    seed(
        &root.path().join("data"),
        &repo,
        now_ns(),
        vec![overdue_add(now_ns() - 2 * DAY)],
    );
    let stdin = json!({
        "session_id": "019b0000-0000-7000-8000-000000000001",
        "turn_id": "019b0000-0000-7000-8000-000000000002",
        "transcript_path": root.path().join("rollout.jsonl"),
        "cwd": repo,
        "hook_event_name": "UserPromptSubmit",
        "model": "gpt-5.4",
        "permission_mode": "default",
        "prompt": "hello"
    })
    .to_string();

    let out = run_as(root.path(), &stdin, "codex");
    assert_eq!(out.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
    let text = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(text.contains("Reboot the NUC"), "{text}");

    let rows = outcomes(root.path());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["hook"], "shown");
    assert_eq!(rows[0]["harness"], "codex", "{}", rows[0]);
}

// ---------------------------------------------------------------------------------------------
// The zoneout nudge (#21 §3.2, §12.4, §12.5, §12.10): claude-code only, local seed file and
// marker only, decided apart from the reminders.
// ---------------------------------------------------------------------------------------------

use cort::seed_store;
use cort::snap_seed::{Note, Seed};

const MIB: u64 = 1024 * 1024;
const COMMAND: &str = "cort zoneout --session s1 --doing \"…\" --next \"…\" --promised \"…\" \
                       --waiting \"…\"";

/// A sparse transcript of exactly `bytes`.
fn transcript(root: &Path, bytes: u64) -> PathBuf {
    let path = root.join("transcript.jsonl");
    fs::File::create(&path).unwrap().set_len(bytes).unwrap();
    path
}

fn prompt(repo: &Path, session: &str, transcript: &Path) -> String {
    json!({"hook_event_name":"UserPromptSubmit","session_id":session,"cwd":repo,
           "transcript_path":transcript})
    .to_string()
}

fn context(out: &std::process::Output) -> Option<String> {
    assert_eq!(out.status.code(), Some(0));
    if out.stdout.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
    Some(
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string(),
    )
}

fn marker_file(root: &Path, session: &str) -> PathBuf {
    let seed = seed_store::seed_path(&root.join("data"), session);
    root.join("data/zoneout-nudge")
        .join(seed.file_name().unwrap())
}

fn marker(root: &Path) -> Option<Value> {
    fs::read(marker_file(root, "s1"))
        .ok()
        .map(|b| serde_json::from_slice(&b).unwrap())
}

fn marker_of(key: i64, base: u64, last: u64) -> Value {
    json!({"note_key": key, "base_bytes": base, "last_nudged_bytes": last})
}

fn write_note(root: &Path, written_at_ns: Option<i64>) {
    let mut seed = Seed {
        note: written_at_ns.map(|at| Note {
            doing: Some("building".into()),
            written_at_ns: at,
            ..Note::default()
        }),
        note_cleared_at_ns: written_at_ns.is_none().then_some(7),
        ..Seed::default()
    };
    seed_store::write_seed(&root.join("data"), "s1", &mut seed).unwrap();
}

/// One prompt with the transcript at `bytes`: the injected text, if any.
fn at(root: &Path, repo: &Path, bytes: u64) -> Option<String> {
    let path = transcript(root, bytes);
    context(&run(root, &prompt(repo, "s1", &path)))
}

const NOTE_AT: i64 = 1_800_000_000_000_000_000;

/// The expected `HH:MM` of an instant in the local zone, computed in the test itself:
/// `cort::snap_seed::local_hhmm` stays crate-private, so this test binary declares its
/// own `localtime_r` (the same minimal FFI `remind.rs` uses) instead of widening the
/// library API for a fixture. Off unix there is no helper to mirror, and the expectation
/// is the raw-ns fallback the production code documents.
#[cfg(unix)]
fn expected_hhmm(ns: i64) -> String {
    use std::os::raw::{c_char, c_int, c_long};
    #[repr(C)]
    struct Tm {
        tm_sec: c_int,
        tm_min: c_int,
        tm_hour: c_int,
        tm_mday: c_int,
        tm_mon: c_int,
        tm_year: c_int,
        tm_wday: c_int,
        tm_yday: c_int,
        tm_isdst: c_int,
        tm_gmtoff: c_long,
        tm_zone: *const c_char,
    }
    extern "C" {
        fn localtime_r(time: *const c_long, out: *mut Tm) -> *mut Tm;
    }
    let secs = c_long::try_from(i128::from(ns).div_euclid(1_000_000_000)).unwrap();
    let mut tm = Tm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 0,
        tm_mon: 0,
        tm_year: 0,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    };
    // SAFETY: both pointers refer to live, initialized values for the whole call;
    // `localtime_r` writes only through `out` and keeps no reference.
    let done = unsafe { localtime_r(&secs, &mut tm) };
    if done.is_null() {
        format!("{ns}ns")
    } else {
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

#[cfg(not(unix))]
fn expected_hhmm(ns: i64) -> String {
    format!("{ns}ns")
}

#[test]
fn nudge_without_a_note_counts_from_zero_and_prints_the_full_command() {
    let root = temp();
    let repo = git_repo(root.path());
    // Below 2 MiB: silent, but the marker starts at 0 (not at the size).
    assert_eq!(at(root.path(), &repo, 2 * MIB - 1), None);
    assert_eq!(marker(root.path()), Some(marker_of(0, 0, 0)));
    let size = 2 * MIB + MIB * 4 / 10;
    assert_eq!(
        at(root.path(), &repo, size).as_deref(),
        Some(
            format!("zoneout note: none yet (transcript 2.4 MiB); write one:\n{COMMAND}").as_str()
        )
    );
    assert_eq!(marker(root.path()), Some(marker_of(0, 0, size)));
    // The next nudge needs another 2 MiB.
    assert_eq!(at(root.path(), &repo, size + 2 * MIB - 1), None);
    assert!(at(root.path(), &repo, size + 2 * MIB).is_some());
    let rows = outcomes(root.path());
    let nudged: Vec<_> = rows.iter().map(|r| r["zoneout_nudged"].clone()).collect();
    assert_eq!(nudged, [json!(0), json!(1), json!(0), json!(1)]);
    // Independent of the reminders' early return (there is no snapshot here).
    assert_eq!(rows[1]["hook"], "no_snapshot");
    assert!(!root.path().join("data/turso-memory.json").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&marker_file(root.path(), "s1")), 0o600);
        assert_eq!(mode(&root.path().join("data/zoneout-nudge")), 0o700);
    }
}

#[test]
fn nudge_for_a_stale_note_shows_growth_from_the_note_baseline() {
    let root = temp();
    let repo = git_repo(root.path());
    write_note(root.path(), Some(NOTE_AT));
    // First sight of a note: the baseline is the size now, however big.
    assert_eq!(at(root.path(), &repo, 10 * MIB), None);
    assert_eq!(
        marker(root.path()),
        Some(marker_of(NOTE_AT, 10 * MIB, 10 * MIB))
    );
    assert_eq!(at(root.path(), &repo, 12 * MIB - 1), None);
    let hhmm = expected_hhmm(NOTE_AT);
    let expected = |growth: &str| {
        format!(
            "zoneout note is stale (written {hhmm}, transcript +{growth} MiB since); update it:\n\
             {COMMAND}"
        )
    };
    let first = 12 * MIB + MIB * 3 / 10;
    assert_eq!(at(root.path(), &repo, first), Some(expected("2.3")));
    assert_eq!(
        marker(root.path()),
        Some(marker_of(NOTE_AT, 10 * MIB, first))
    );
    assert_eq!(at(root.path(), &repo, first + MIB), None);
    // Shown from the note's baseline, not from the last nudge.
    assert_eq!(
        at(root.path(), &repo, first + 2 * MIB),
        Some(expected("4.3"))
    );
}

#[test]
fn nudge_restarts_the_count_on_a_new_note_and_on_a_clear() {
    let root = temp();
    let repo = git_repo(root.path());
    write_note(root.path(), Some(NOTE_AT));
    assert_eq!(at(root.path(), &repo, MIB), None);
    write_note(root.path(), Some(NOTE_AT + 1));
    assert_eq!(at(root.path(), &repo, 9 * MIB), None);
    assert_eq!(
        marker(root.path()),
        Some(marker_of(NOTE_AT + 1, 9 * MIB, 9 * MIB))
    );
    write_note(root.path(), None);
    assert_eq!(at(root.path(), &repo, 15 * MIB), None);
    assert_eq!(marker(root.path()), Some(marker_of(0, 15 * MIB, 15 * MIB)));
    let text = at(root.path(), &repo, 17 * MIB).unwrap();
    assert!(
        text.starts_with("zoneout note: none yet (transcript 17.0 MiB); write one:\n"),
        "{text}"
    );
}

#[test]
fn nudge_reads_a_shrunken_transcript_as_no_growth() {
    let root = temp();
    let repo = git_repo(root.path());
    write_note(root.path(), Some(NOTE_AT));
    assert_eq!(at(root.path(), &repo, 10 * MIB), None);
    assert_eq!(at(root.path(), &repo, MIB), None);
    assert_eq!(
        marker(root.path()),
        Some(marker_of(NOTE_AT, 10 * MIB, 10 * MIB))
    );
    assert_eq!(outcomes(root.path()).len(), 2, "no panic ate a row");
}

#[test]
fn nudge_needs_a_regular_transcript_and_otherwise_leaves_the_marker_alone() {
    let root = temp();
    let repo = git_repo(root.path());
    let big = transcript(root.path(), 9 * MIB);
    let link = root.path().join("link.jsonl");
    std::os::unix::fs::symlink(&big, &link).unwrap();
    let missing = root.path().join("missing.jsonl");
    let unusable = [link, missing, repo.clone()];
    for path in &unusable {
        assert_eq!(context(&run(root.path(), &prompt(&repo, "s1", path))), None);
    }
    assert_eq!(context(&run(root.path(), &payload(&repo, "s1"))), None);
    assert!(
        !root.path().join("data/zoneout-nudge").exists(),
        "never created"
    );
    // An existing marker is not changed either (a new note would otherwise reset it).
    assert_eq!(at(root.path(), &repo, MIB), None);
    let before = fs::read(marker_file(root.path(), "s1")).unwrap();
    write_note(root.path(), Some(NOTE_AT));
    for path in &unusable {
        assert_eq!(context(&run(root.path(), &prompt(&repo, "s1", path))), None);
    }
    assert_eq!(fs::read(marker_file(root.path(), "s1")).unwrap(), before);
}

#[test]
fn nudge_is_claude_code_only() {
    let root = temp();
    let repo = git_repo(root.path());
    let path = transcript(root.path(), 9 * MIB);
    let out = run_as(root.path(), &prompt(&repo, "s1", &path), "codex");
    assert_eq!(context(&out), None);
    assert!(!root.path().join("data/zoneout-nudge").exists());
    assert_eq!(outcomes(root.path())[0]["zoneout_nudged"], 0);
}

#[test]
fn nudge_follows_the_reminders_after_an_empty_line_and_survives_every_early_return() {
    let root = temp();
    let repo = git_repo(root.path());
    seed(
        &root.path().join("data"),
        &repo,
        now_ns(),
        vec![overdue_add(now_ns() - 2 * DAY)],
    );
    let nudge = format!("zoneout note: none yet (transcript 3.0 MiB); write one:\n{COMMAND}");
    let text = at(root.path(), &repo, 3 * MIB).unwrap();
    let (reminders, tail) = text.split_once("\n\n").expect("an empty line");
    assert!(reminders.contains("Reboot the NUC"), "{text}");
    assert_eq!(tail, nudge);

    // No project, then a stale snapshot: the nudge still prints.
    let path = transcript(root.path(), 3 * MIB);
    let bare = root.path().join("bare");
    fs::create_dir(&bare).unwrap();
    fs::remove_dir_all(root.path().join("data/zoneout-nudge")).unwrap();
    assert_eq!(
        context(&run(root.path(), &prompt(&bare, "s1", &path))),
        Some(nudge.clone())
    );
    // Snapshot writes refuse to replace a newer snapshot with an older one.
    fs::remove_dir_all(root.path().join("data/remind-snapshot")).unwrap();
    seed(
        &root.path().join("data"),
        &repo,
        now_ns() - 4 * DAY,
        vec![overdue_add(now_ns() - 6 * DAY)],
    );
    fs::remove_dir_all(root.path().join("data/zoneout-nudge")).unwrap();
    let text = context(&run(root.path(), &prompt(&repo, "s1", &path))).unwrap();
    assert!(
        text.starts_with("cort reminders: the local snapshot is from "),
        "{text}"
    );
    assert!(text.ends_with(&format!("\n\n{nudge}")), "{text}");
    let rows = outcomes(root.path());
    assert_eq!(rows[1]["hook"], "no_project");
    assert_eq!(rows[2]["hook"], "stale_snapshot");
}

#[test]
fn nudge_rewrites_an_undecodable_marker_and_sweeps_the_marker_directory() {
    let root = temp();
    let repo = git_repo(root.path());
    let dir = root.path().join("data/zoneout-nudge");
    fs::create_dir_all(&dir).unwrap();
    fs::write(marker_file(root.path(), "s1"), "not json").unwrap();
    let old = |name: &str, days: u64| {
        let path = dir.join(name);
        let file = fs::File::create(&path).unwrap();
        file.set_modified(
            std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400),
        )
        .unwrap();
        path
    };
    let stale_marker = old("old.json", 8);
    let stale_tmp = old(".tmp.1.2.tmp", 1);
    let young = old("young.json", 6);
    assert!(at(root.path(), &repo, 3 * MIB).is_some(), "counts as none");
    assert_eq!(marker(root.path()), Some(marker_of(0, 0, 3 * MIB)));
    assert!(!stale_marker.exists() && !stale_tmp.exists());
    assert!(young.exists());
}

#[test]
fn nudge_keys_the_marker_and_the_note_by_the_normalized_session() {
    let root = temp();
    let repo = git_repo(root.path());
    write_note(root.path(), Some(NOTE_AT));
    let path = transcript(root.path(), 3 * MIB);
    assert_eq!(
        context(&run(root.path(), &prompt(&repo, " s1 ", &path))),
        None
    );
    assert_eq!(
        marker(root.path()),
        Some(marker_of(NOTE_AT, 3 * MIB, 3 * MIB))
    );
}

#[test]
fn hook_remind_normalizes_the_reminders_shown_set_too() {
    let root = temp();
    let repo = git_repo(root.path());
    seed(
        &root.path().join("data"),
        &repo,
        now_ns(),
        vec![overdue_add(now_ns() - 2 * DAY)],
    );
    let path = transcript(root.path(), 0);
    assert!(context(&run(root.path(), &prompt(&repo, " s1 ", &path)))
        .unwrap()
        .contains("Reboot the NUC"));
    assert_eq!(
        context(&run(root.path(), &prompt(&repo, "s1", &path))),
        None
    );
    for session in ["   ", "s1\n"] {
        assert_eq!(
            context(&run(root.path(), &prompt(&repo, session, &path))),
            None
        );
    }
}

#[test]
fn nudge_refuses_symlinked_marker_storage_and_failed_writes_are_silent() {
    use std::os::unix::fs::symlink;
    let root = temp();
    let repo = git_repo(root.path());
    let dir = root.path().join("data/zoneout-nudge");
    fs::create_dir_all(&dir).unwrap();
    let foreign = root.path().join("foreign");
    fs::write(&foreign, b"not json").unwrap();
    let path = marker_file(root.path(), "s1");
    symlink(&foreign, &path).unwrap();
    assert_eq!(at(root.path(), &repo, 9 * MIB), None);
    assert_eq!(fs::read(&foreign).unwrap(), b"not json");
    fs::remove_file(&path).unwrap();
    fs::remove_dir(&dir).unwrap();
    let elsewhere = root.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, &dir).unwrap();
    assert_eq!(at(root.path(), &repo, 9 * MIB), None);
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    fs::remove_file(&dir).unwrap();
    fs::write(&dir, "cannot create a directory here").unwrap();
    assert_eq!(at(root.path(), &repo, 9 * MIB), None);
    assert_eq!(outcomes(root.path()).last().unwrap()["zoneout_nudged"], 0);
}
