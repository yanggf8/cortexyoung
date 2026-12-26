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

fn command(root: &Path, harness: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cort"));
    command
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
        .stderr(Stdio::piped());
    command
}

fn run_as(root: &Path, stdin: &str, harness: &str) -> std::process::Output {
    let mut child = command(root, harness).spawn().unwrap();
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

// ---- a3: return detection and the coordinator line ----

use cort::afk::{self, EventKind, PresenceEvent};
use cort::afk_local::{self, MaybeBackSpawner, PromptInput};

fn presence(id: &str, kind: EventKind, at_ns: i128) -> PresenceEvent {
    PresenceEvent {
        id: id.into(),
        kind,
        at_ns,
        until_ns: None,
        note: None,
        quote: None,
        host: None,
        session: None,
        harness: None,
        prompt_sha256: None,
    }
}

/// An AFK snapshot for the period `away`, stamped `age_ns` ago.
fn afk_snapshot_at(data: &Path, away: &str, maybe_back: bool, age_ns: i128) {
    let now = now_ns();
    // Later periods have later events, as in the real append-only table.
    let at = now - 60_000_000_000 + i128::from(away.as_bytes()[away.len() - 1]);
    let mut events = vec![presence(away, EventKind::Away, at)];
    if maybe_back {
        events.push(presence(
            &afk::maybe_back_id(away),
            EventKind::MaybeBack,
            at + 1,
        ));
    }
    cort::afk_snapshot::write(data, &afk::fold(events, now), now - age_ns).unwrap();
}

#[derive(Default)]
struct Spawns(
    Vec<(String, String, String, String)>,
    Vec<(String, String, String, String)>,
);

impl MaybeBackSpawner for Spawns {
    fn spawn(
        &mut self,
        session: &str,
        sha: &str,
        away_id: &str,
        harness: &str,
    ) -> std::io::Result<()> {
        self.0
            .push((session.into(), sha.into(), away_id.into(), harness.into()));
        Ok(())
    }

    fn spawn_back_dot(
        &mut self,
        session: &str,
        sha: &str,
        away_id: &str,
        harness: &str,
    ) -> std::io::Result<()> {
        self.1
            .push((session.into(), sha.into(), away_id.into(), harness.into()));
        Ok(())
    }
}

fn on_prompt(
    data: &Path,
    session: &str,
    prompt: &str,
    spawner: &mut dyn MaybeBackSpawner,
) -> afk_local::PromptAfk {
    on_prompt_env(data, session, prompt, Some("cli"), None, spawner)
}

fn on_prompt_env(
    data: &Path,
    session: &str,
    prompt: &str,
    entrypoint: Option<&str>,
    wake_claim: Option<&str>,
    spawner: &mut dyn MaybeBackSpawner,
) -> afk_local::PromptAfk {
    on_prompt_env_dot(data, session, prompt, entrypoint, wake_claim, None, spawner)
}

fn on_prompt_env_dot(
    data: &Path,
    session: &str,
    prompt: &str,
    entrypoint: Option<&str>,
    wake_claim: Option<&str>,
    dot_return: Option<&str>,
    spawner: &mut dyn MaybeBackSpawner,
) -> afk_local::PromptAfk {
    afk_local::on_prompt(
        data,
        &PromptInput {
            session: Some(session),
            prompt,
            harness: "claude-code",
            entrypoint,
            wake_claim,
            dot_return,
        },
        || Some("proj".to_string()),
        now_ns(),
        spawner,
    )
}

const ABC_SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

#[test]
fn unprefixed_prompt_while_afk_spawns_once_per_period() {
    let root = temp();
    let data = root.path().join("data");
    afk_snapshot_at(&data, "away000000000001", false, 0);
    let mut spawns = Spawns::default();
    let first = on_prompt(&data, "s1", "abc", &mut spawns);
    assert_eq!(
        (first.state, first.prefixed, first.spawned),
        ("afk", false, true)
    );
    // The child carries the away id its snapshot saw (fix2 §4).
    assert_eq!(
        spawns.0,
        vec![(
            "s1".into(),
            ABC_SHA.into(),
            "away000000000001".into(),
            "claude-code".into()
        )]
    );
    // Neither a second prompt nor a second session spawns in the same period.
    let second = on_prompt(&data, "s1", "abc", &mut spawns);
    let other = on_prompt(&data, "s2", "still here", &mut spawns);
    assert!(!second.spawned && second.lines.is_empty());
    assert!(!other.spawned);
    assert_eq!(spawns.0.len(), 1);
    // A new away id is a new period.
    afk_snapshot_at(&data, "away000000000002", false, 0);
    assert!(on_prompt(&data, "s1", "abc", &mut spawns).spawned);
    assert_eq!(spawns.0.len(), 2);
}

#[test]
fn not_a_return_prompts_never_spawn() {
    let root = temp();
    let data = root.path().join("data");
    afk_snapshot_at(&data, "away000000000001", false, 0);
    let mut spawns = Spawns::default();
    for prompt in [
        "[claudecat wake] x",
        "  [NUC wake] x",
        "<task-notification>",
        "[SYSTEM NOTIFICATION - NOT USER INPUT]",
        "/loop 5m x",
        "<cross-session-message from=\"uds:/x\">\nhi\n</cross-session-message>",
        "<agent-message from=\"a1\">\n[Subagent hand-back] report\n</agent-message>",
    ] {
        let seen = on_prompt(&data, "s1", prompt, &mut spawns);
        assert!(
            seen.prefixed && !seen.spawned && seen.lines.is_empty(),
            "{prompt}"
        );
    }
    let empty = on_prompt(&data, "s1", "  ", &mut spawns);
    assert!(!empty.prefixed && !empty.spawned);
    assert!(spawns.0.is_empty());
}

#[test]
fn dispatched_runs_never_spawn_and_cli_unset_or_other_entrypoints_do() {
    // Each of the two headless marks alone suppresses an otherwise-return prompt.
    for (entrypoint, wake_claim) in [
        (Some("sdk-cli"), None),
        (Some("sdk-cli"), Some("1")),
        (Some("cli"), Some("0")),
        (Some("cli"), Some(" 0 ")),
    ] {
        let root = temp();
        let data = root.path().join("data");
        afk_snapshot_at(&data, "away000000000001", false, 0);
        let mut spawns = Spawns::default();
        let seen = on_prompt_env(&data, "s1", "abc", entrypoint, wake_claim, &mut spawns);
        assert!(
            seen.headless && !seen.prefixed && !seen.spawned && seen.lines.is_empty(),
            "{entrypoint:?} {wake_claim:?}"
        );
        assert!(spawns.0.is_empty(), "{entrypoint:?} {wake_claim:?}");
        // `afk_prefixed` keeps its meaning under a headless run.
        let seen = on_prompt_env(
            &data,
            "s1",
            "[NUC wake] x",
            entrypoint,
            wake_claim,
            &mut spawns,
        );
        assert!(
            seen.headless && seen.prefixed && !seen.spawned,
            "{entrypoint:?}"
        );
    }
    // `cli`, unset, and a made-up non-sdk entrypoint all spawn.
    for (entrypoint, wake_claim) in [
        (Some("cli"), None),
        (None, None),
        (Some("made-up-entrypoint"), None),
    ] {
        let root = temp();
        let data = root.path().join("data");
        afk_snapshot_at(&data, "away000000000001", false, 0);
        let mut spawns = Spawns::default();
        let seen = on_prompt_env(&data, "s1", "abc", entrypoint, wake_claim, &mut spawns);
        assert!(
            !seen.headless && seen.spawned && spawns.0.len() == 1 && seen.lines.len() == 1,
            "{entrypoint:?} {wake_claim:?}"
        );
    }
}

#[test]
fn a_headless_run_never_takes_the_coordinators_ask_line() {
    let root = temp();
    let data = root.path().join("data");
    afk_local::record_coordinator(&data, "proj", "coord", true);
    afk_snapshot_at(&data, "away000000000001", true, 0);
    let mut spawns = Spawns::default();
    // A prompt that would otherwise take the ask line (as in the coordinator test below).
    let seen = on_prompt_env(
        &data,
        "coord",
        "[NUC wake] x",
        Some("sdk-cli"),
        None,
        &mut spawns,
    );
    assert!(seen.headless && seen.lines.is_empty() && seen.ask.is_none());
    // The ask was not spent: the coordinator's next real prompt still gets it, once (the
    // library peek spends nothing; committing it is the caller's after-output step, done
    // here the way `main` does it).
    let seen = on_prompt(&data, "coord", "[NUC wake] x", &mut Spawns::default());
    assert_eq!(seen.lines, [ASK]);
    seen.ask.unwrap().commit();
    assert!(
        on_prompt(&data, "coord", "[NUC wake] x", &mut Spawns::default())
            .lines
            .is_empty()
    );
}

#[test]
fn present_unknown_and_stale_never_spawn() {
    let root = temp();
    let data = root.path().join("data");
    let mut spawns = Spawns::default();
    let seen = on_prompt(&data, "s1", "abc", &mut spawns);
    assert_eq!((seen.state, seen.spawned), ("unknown", false));
    afk_snapshot_at(&data, "away000000000001", false, 11 * 60_000_000_000);
    let seen = on_prompt(&data, "s1", "abc", &mut spawns);
    assert_eq!((seen.state, seen.spawned), ("stale", false));
    fs::remove_file(data.join("afk-snapshot.json")).unwrap();
    cort::afk_snapshot::write(&data, &afk::fold(vec![], now_ns()), now_ns()).unwrap();
    let seen = on_prompt(&data, "s1", "abc", &mut spawns);
    assert_eq!((seen.state, seen.spawned), ("present", false));
    assert!(spawns.0.is_empty());
}

#[test]
fn a_failed_spawn_leaves_the_period_open() {
    struct Failing;
    impl MaybeBackSpawner for Failing {
        fn spawn(&mut self, _: &str, _: &str, _: &str, _: &str) -> std::io::Result<()> {
            Err(std::io::Error::other("no"))
        }
    }
    let root = temp();
    let data = root.path().join("data");
    afk_snapshot_at(&data, "away000000000001", false, 0);
    let seen = on_prompt(&data, "s1", "abc", &mut Failing);
    assert!(!seen.spawned && seen.lines.is_empty());
    assert!(on_prompt(&data, "s1", "abc", &mut Spawns::default()).spawned);
}

#[test]
fn a_lone_dot_spawns_back_dot_once_even_after_maybe_back_and_suppresses_the_ask() {
    let root = temp();
    let data = root.path().join("data");
    afk_local::record_coordinator(&data, "proj", "coord", true);
    let mut spawns = Spawns::default();
    afk_snapshot_at(&data, "away000000000001", false, 0);
    // The weak signal first: an ordinary prompt claims this period's maybe-back.
    let first = on_prompt(&data, "s1", "abc", &mut spawns);
    assert!(first.spawned && !first.explicit_return);
    // The snapshot now carries the landed maybe_back; the coordinator would be asked next.
    afk_snapshot_at(&data, "away000000000001", true, 0);
    // sha256(" . ") — the hash of the prompt as typed, whitespace included.
    let dot_sha = "94efe43a3fe0308079c2ca927b902ed22c28f70c9249e1ff814ab36f2fed8a4f";
    let seen = on_prompt(&data, "coord", " . ", &mut spawns);
    assert!(
        seen.explicit_return && !seen.spawned && seen.ask.is_none(),
        "{:?}",
        seen.lines
    );
    assert_eq!(
        seen.lines,
        [afk_local::EXPLICIT_RETURN_LINE.to_string()],
        "the explicit signal replaces the coordinator question"
    );
    assert_eq!(
        spawns.1,
        vec![(
            "coord".into(),
            dot_sha.to_string(),
            "away000000000001".into(),
            "claude-code".into()
        )]
    );
    assert_eq!(spawns.0.len(), 1, "no second maybe-back for the dot");
    // A second `.` in the same period spawns nothing and still takes no ask.
    let second = on_prompt(&data, "coord", ".", &mut spawns);
    assert!(!second.explicit_return && second.lines.is_empty() && second.ask.is_none());
    assert_eq!(spawns.1.len(), 1);
}

#[test]
fn a_lone_dot_from_a_headless_run_spawns_nothing_and_shows_no_ask() {
    let root = temp();
    let data = root.path().join("data");
    afk_local::record_coordinator(&data, "proj", "coord", true);
    afk_snapshot_at(&data, "away000000000001", true, 0);
    let mut spawns = Spawns::default();
    for (entrypoint, wake_claim) in [(Some("sdk-cli"), None), (Some("cli"), Some("0"))] {
        let seen = on_prompt_env(&data, "coord", ".", entrypoint, wake_claim, &mut spawns);
        assert!(
            seen.headless && !seen.explicit_return && seen.lines.is_empty() && seen.ask.is_none(),
            "{entrypoint:?} {wake_claim:?}"
        );
    }
    assert!(spawns.0.is_empty() && spawns.1.is_empty());
}

#[test]
fn dot_return_opt_out_makes_a_lone_dot_an_ordinary_return() {
    let root = temp();
    let data = root.path().join("data");
    afk_snapshot_at(&data, "away000000000001", false, 0);
    let mut spawns = Spawns::default();
    let seen = on_prompt_env_dot(
        &data,
        "s1",
        ".",
        Some("cli"),
        None,
        Some(" 0 "),
        &mut spawns,
    );
    assert!(
        !seen.explicit_return && seen.spawned,
        "opted out: the dot is a may-be-back"
    );
    assert_eq!(spawns.0.len(), 1);
    assert!(spawns.1.is_empty());
    // Unset keeps the convention, in a fresh period.
    afk_snapshot_at(&data, "away000000000002", false, 0);
    let seen = on_prompt(&data, "s1", ".", &mut spawns);
    assert!(seen.explicit_return && spawns.1.len() == 1);
}

#[test]
fn a_failed_back_dot_spawn_leaves_the_period_open_for_the_next_dot() {
    struct Failing;
    impl MaybeBackSpawner for Failing {
        fn spawn(&mut self, _: &str, _: &str, _: &str, _: &str) -> std::io::Result<()> {
            Err(std::io::Error::other("no"))
        }
        // `spawn_back_dot` keeps the trait default: a refusal.
    }
    let root = temp();
    let data = root.path().join("data");
    afk_snapshot_at(&data, "away000000000001", false, 0);
    let seen = on_prompt(&data, "s1", ".", &mut Failing);
    assert!(!seen.explicit_return && seen.lines.is_empty());
    assert!(on_prompt(&data, "s1", ".", &mut Spawns::default()).explicit_return);
}

#[test]
fn the_may_be_back_line_is_exact_with_known_and_unknown_counts() {
    let root = temp();
    let data = root.path().join("data");
    let mut spawns = Spawns::default();
    afk_snapshot_at(&data, "away000000000001", false, 0);
    assert_eq!(
        on_prompt(&data, "s1", "abc", &mut spawns).lines,
        ["the supervisor may be back (an unprefixed message arrived); open questions unknown: the coordinator confirms, see cort afk status"]
    );
    afk_local::write_counts(&data, "proj", Some(2), Some(5), now_ns());
    afk_snapshot_at(&data, "away000000000002", false, 0);
    assert_eq!(
        on_prompt(&data, "s1", "abc", &mut spawns).lines,
        ["the supervisor may be back (an unprefixed message arrived); 2 open questions here, 5 in all: the coordinator confirms, see cort afk status"]
    );
    // One unknown count is not filled in.
    fs::remove_dir_all(&data).unwrap();
    afk_local::write_counts(&data, "proj", Some(2), None, now_ns());
    afk_snapshot_at(&data, "away000000000003", false, 0);
    assert!(
        on_prompt(&data, "s1", "abc", &mut spawns).lines[0].contains("; open questions unknown: ")
    );
}

const ASK: &str = "supervisor may be back: ask once \"are you back?\"; on yes, cort afk off --quote \"<their words>\", then ask the open questions one at a time, most important first, after closing stale ones";

#[test]
fn only_the_coordinator_gets_the_ask_line_and_only_once_per_period() {
    let root = temp();
    let data = root.path().join("data");
    afk_local::record_coordinator(&data, "proj", "coord", true);
    let ask = |session: &str| {
        // A not-a-return prompt: the ask line does not depend on who typed. Committing the
        // peeked ask stands in for the caller's after-output step (fix2 §3).
        let seen = on_prompt(&data, session, "[NUC wake] x", &mut Spawns::default());
        let lines = seen.lines;
        if let Some(ask) = seen.ask {
            ask.commit();
        }
        lines
    };
    afk_snapshot_at(&data, "away000000000001", false, 0);
    assert!(ask("coord").is_empty(), "no maybe_back_at yet");
    afk_snapshot_at(&data, "away000000000001", true, 0);
    assert!(ask("worker").is_empty());
    assert_eq!(ask("coord"), [ASK]);
    assert!(ask("coord").is_empty(), "once");
    afk_snapshot_at(&data, "away000000000002", true, 0);
    assert_eq!(ask("coord"), [ASK], "a new period asks again");
    // Losing the lease ends it; another session's record is not removed by a non-holder.
    afk_snapshot_at(&data, "away000000000003", true, 0);
    afk_local::record_coordinator(&data, "proj", "worker", false);
    assert!(afk_local::holds_coordinator(&data, "proj", "coord"));
    afk_local::record_coordinator(&data, "proj", "coord", false);
    assert!(ask("coord").is_empty());
}

#[test]
fn the_project_is_never_resolved_on_a_non_spawning_prompt() {
    use std::cell::Cell;
    let root = temp();
    let data = root.path().join("data");
    afk_local::record_coordinator(&data, "proj", "coord", true);
    afk_snapshot_at(&data, "away000000000001", true, 0);
    let calls = Cell::new(0usize);
    let run = |session: &str, prompt: &str, spawner: &mut dyn MaybeBackSpawner| {
        afk_local::on_prompt(
            &data,
            &PromptInput {
                session: Some(session),
                prompt,
                harness: "claude-code",
                entrypoint: Some("cli"),
                wake_claim: None,
                dot_return: None,
            },
            || {
                calls.set(calls.get() + 1);
                Some("proj".to_string())
            },
            now_ns(),
            spawner,
        )
    };
    // A worker with a maybe_back pending: no resolution, no ask.
    let seen = run("worker", "[NUC wake] x", &mut Spawns::default());
    assert!(seen.lines.is_empty() && seen.ask.is_none());
    assert_eq!(calls.get(), 0, "a worker resolved the project");
    // The coordinator being asked: the line shows, still no resolution.
    let seen = run("coord", "[NUC wake] x", &mut Spawns::default());
    assert_eq!(seen.lines, [ASK]);
    assert_eq!(calls.get(), 0, "the ask resolved the project");
    let ask = seen.ask.expect("the shown line carries its pending ask");
    // Peeking spent nothing: a second peek still finds the ask.
    assert!(
        afk_local::peek_ask_local(&data, "coord", Some(1), Some("away000000000001")).is_some(),
        "the peek spent the ask"
    );
    ask.commit();
    assert!(
        afk_local::peek_ask_local(&data, "coord", Some(1), Some("away000000000001")).is_none(),
        "the commit did not spend the ask"
    );
    // The coordinator already asked (marker spent): again no resolution.
    let seen = run("coord", "[NUC wake] x", &mut Spawns::default());
    assert!(seen.lines.is_empty() && seen.ask.is_none());
    assert_eq!(calls.get(), 0, "an asked coordinator resolved the project");
    // A spawning prompt resolves exactly once (the counts line), in a fresh period whose
    // snapshot carries no maybe_back yet.
    afk_snapshot_at(&data, "away000000000002", false, 0);
    let seen = run("s1", "abc", &mut Spawns::default());
    assert!(seen.spawned);
    assert_eq!(calls.get(), 1, "a spawning prompt resolves once");
}

#[test]
fn a_prompt_records_shown_reminder_keys_and_spends_the_ask_in_one_run() {
    let root = temp();
    let repo = git_repo(root.path());
    let data = root.path().join("data");
    seed(
        &data,
        &repo,
        now_ns(),
        vec![overdue_add(now_ns() - 2 * DAY)],
    );
    afk_snapshot_at(&data, "away000000000001", true, 0);
    let project = cort::memory_store::session_project_ids(&repo).unwrap().0;
    afk_local::record_coordinator(&data, &project, "coord", true);
    let first = run(root.path(), &payload(&repo, "coord"));
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    let text = context(&first).expect("the reminder and the ask");
    assert!(text.contains("Reboot the NUC"), "{text}");
    assert!(text.contains(ASK), "{text}");
    // Both after-output writes landed: the shown key and the spent ask.
    let shown = cort::remind_snapshot::read_shown(&data, "coord");
    assert_eq!(shown.len(), 1, "the shown key was lost: {shown:?}");
    assert!(afk_local::peek_ask_local(&data, "coord", Some(1), Some("away000000000001")).is_none());
    let second = run(root.path(), &payload(&repo, "coord"));
    assert!(second.stdout.is_empty(), "{second:?}");
}

/// The reader of stdout is gone before the hook writes: the ask was never shown, so it is unspent.
#[test]
fn an_output_that_could_not_be_written_leaves_the_ask_unspent() {
    let root = temp();
    let repo = git_repo(root.path());
    let data = root.path().join("data");
    afk_snapshot_at(&data, "away000000000001", true, 0);
    let project = cort::memory_store::session_project_ids(&repo).unwrap().0;
    afk_local::record_coordinator(&data, &project, "coord", true);
    let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
    drop(reader);
    let mut child = command(root.path(), "claude-code")
        .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(payload(&repo, "coord").as_bytes()).unwrap();
    drop(pipe);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let next = run(root.path(), &payload(&repo, "coord"));
    assert!(
        context(&next).is_some_and(|text| text.contains(ASK)),
        "{next:?}"
    );
}

fn run_seam(root: &Path, args: &[&str], stdin: &str) -> std::process::Output {
    run_seam_env(root, args, stdin, Some("cli"), None)
}

/// As [`run_seam`], with the two AFK-headless variables set explicitly: a test run inside a
/// dispatched session inherits `CORT_WAKE_CLAIM=0` (and an `sdk-` entrypoint), so neither may
/// leak in and make a test pass or fail by accident.
fn run_seam_env(
    root: &Path,
    args: &[&str],
    stdin: &str,
    entrypoint: Option<&str>,
    wake_claim: Option<&str>,
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cort"));
    command
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", root)
        .env("CORT_MEMORY_DIR", root.join("data"))
        .env("CORT_CACHE_DIR", root.join("cache"))
        .env("CORT_MACHINE_ID", "self")
        .env("CORT_TEST_WAKE_SQLITE_DB", root.join("presence.db"));
    match entrypoint {
        Some(value) => {
            command.env("CLAUDE_CODE_ENTRYPOINT", value);
        }
        None => {
            command.env_remove("CLAUDE_CODE_ENTRYPOINT");
        }
    }
    match wake_claim {
        Some(value) => {
            command.env("CORT_WAKE_CLAIM", value);
        }
        None => {
            command.env_remove("CORT_WAKE_CLAIM");
        }
    }
    let mut child = command
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    let _ = pipe.write_all(stdin.as_bytes());
    drop(pipe);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
    out
}

/// The detached child's own `afk` usage rows for one verb, waiting until `want` finished.
fn afk_children(root: &Path, verb: &str, want: usize) -> usize {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let db = rusqlite::Connection::open(root.join("cache/usage.db")).unwrap();
        let n: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM command_log WHERE command = 'afk' AND args_summary LIKE ?",
                [format!("%{verb}%")],
                |r| r.get(0),
            )
            .unwrap();
        if n as usize >= want || std::time::Instant::now() > deadline {
            return n as usize;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn maybe_back_children(root: &Path, want: usize) -> usize {
    afk_children(root, "maybe-back", want)
}

fn back_dot_children(root: &Path, want: usize) -> usize {
    afk_children(root, "back-dot", want)
}

fn presence_kinds(root: &Path) -> Vec<(String, Option<String>)> {
    let db = rusqlite::Connection::open(root.join("presence.db")).unwrap();
    let mut stmt = db
        .prepare("SELECT kind, prompt_sha256 FROM supervisor_presence ORDER BY rowid")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn hook_remind_spawns_the_real_maybe_back_child_and_records_counts_only() {
    let root = temp();
    let repo = git_repo(root.path());
    fs::create_dir_all(root.path().join("data")).unwrap();
    fs::write(
        root.path().join("data/turso-memory.json"),
        json!({"url":"https://example.test","token":"test"}).to_string(),
    )
    .unwrap();
    run_seam(root.path(), &["afk", "on", "--quote", "gone"], "");
    let stdin =
        json!({"hook_event_name":"UserPromptSubmit","session_id":"s1","cwd":repo,"prompt":"abc"})
            .to_string();
    let hook = ["hook-remind", "--harness", "claude-code"];
    let first = run_seam(root.path(), &hook, &stdin);
    let text = context(&first).expect("a line");
    assert!(
        text.contains("the supervisor may be back (an unprefixed message arrived)"),
        "{text}"
    );
    assert_eq!(maybe_back_children(root.path(), 1), 1);
    let second = run_seam(root.path(), &hook, &stdin);
    assert!(second.stdout.is_empty(), "{second:?}");
    // The hook records the question, never the answer: no `back` row.
    assert_eq!(
        presence_kinds(root.path()),
        vec![
            ("away".to_string(), None),
            ("maybe_back".to_string(), Some(ABC_SHA.to_string())),
        ]
    );
    let rows = outcomes(root.path());
    let fields = |row: &Value| {
        (
            row["afk_state"].clone(),
            row["afk_prefixed"].clone(),
            row["afk_headless"].clone(),
            row["afk_maybe_back_spawned"].clone(),
        )
    };
    assert_eq!(
        fields(&rows[0]),
        (json!("afk"), json!(0), json!(0), json!(1))
    );
    assert_eq!(
        fields(&rows[1]),
        (json!("afk"), json!(0), json!(0), json!(0))
    );
    assert!(!rows[0].to_string().contains("abc"), "{}", rows[0]);

    let wake = json!({"hook_event_name":"UserPromptSubmit","session_id":"s1","cwd":repo,"prompt":"[NUC wake] x"})
        .to_string();
    run_seam(root.path(), &hook, &wake);
    let rows = outcomes(root.path());
    assert_eq!(
        fields(&rows[2]),
        (json!("afk"), json!(1), json!(0), json!(0))
    );
}

#[test]
fn hook_remind_a_lone_dot_spawns_the_real_back_dot_child_and_records_counts_only() {
    let root = temp();
    let repo = git_repo(root.path());
    fs::create_dir_all(root.path().join("data")).unwrap();
    fs::write(
        root.path().join("data/turso-memory.json"),
        json!({"url":"https://example.test","token":"test"}).to_string(),
    )
    .unwrap();
    run_seam(root.path(), &["afk", "on", "--quote", "gone"], "");
    let stdin =
        json!({"hook_event_name":"UserPromptSubmit","session_id":"s1","cwd":repo,"prompt":"."})
            .to_string();
    let hook = ["hook-remind", "--harness", "claude-code"];
    let first = run_seam(root.path(), &hook, &stdin);
    let text = context(&first).expect("the explicit-return line");
    assert!(
        text.contains("supervisor explicit return (.): guarded afk-off requested"),
        "{text}"
    );
    assert_eq!(back_dot_children(root.path(), 1), 1);
    assert_eq!(
        maybe_back_children(root.path(), 0),
        0,
        "no maybe-back for a dot"
    );
    // sha256(".").
    let dot_sha = "cdb4ee2aea69cc6a83331bbe96dc2caa9a299d21329efb0336fc02a82e1839a8";
    assert_eq!(
        presence_kinds(root.path()),
        vec![
            ("away".to_string(), None),
            ("back".to_string(), Some(dot_sha.to_string())),
        ]
    );
    let db = rusqlite::Connection::open(root.path().join("presence.db")).unwrap();
    let quote: String = db
        .query_row(
            "SELECT quote FROM supervisor_presence WHERE kind = 'back'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(quote, ".");
    let rows = outcomes(root.path());
    let last = rows.last().unwrap();
    assert_eq!(
        (
            last["afk_state"].clone(),
            last["afk_prefixed"].clone(),
            last["afk_headless"].clone(),
            last["afk_maybe_back_spawned"].clone(),
            last["afk_explicit_return"].clone(),
        ),
        (json!("afk"), json!(0), json!(0), json!(0), json!(1))
    );
    assert!(
        !last.to_string().contains(dot_sha),
        "row leaks the sha: {last}"
    );
    // The verb refreshed the snapshot to present: a second `.` spawns nothing.
    let second = run_seam(root.path(), &hook, &stdin);
    assert!(second.stdout.is_empty(), "{second:?}");
    assert_eq!(back_dot_children(root.path(), 1), 1);
    assert_eq!(presence_kinds(root.path()).len(), 2);
}

#[test]
fn hook_remind_a_dispatched_run_never_spawns_and_records_headless() {
    let root = temp();
    let repo = git_repo(root.path());
    fs::create_dir_all(root.path().join("data")).unwrap();
    fs::write(
        root.path().join("data/turso-memory.json"),
        json!({"url":"https://example.test","token":"test"}).to_string(),
    )
    .unwrap();
    run_seam(root.path(), &["afk", "on", "--quote", "gone"], "");
    let stdin =
        json!({"hook_event_name":"UserPromptSubmit","session_id":"s1","cwd":repo,"prompt":"abc"})
            .to_string();
    let hook = ["hook-remind", "--harness", "claude-code"];
    // An `sdk-cli` dispatch (the `claude -p` interception): no line, no child, no row.
    let dispatched = run_seam_env(root.path(), &hook, &stdin, Some("sdk-cli"), None);
    assert!(dispatched.stdout.is_empty(), "{dispatched:?}");
    assert_eq!(maybe_back_children(root.path(), 0), 0);
    assert_eq!(
        presence_kinds(root.path()),
        vec![("away".to_string(), None)]
    );
    let rows = outcomes(root.path());
    assert_eq!(
        (
            rows[0]["afk_state"].clone(),
            rows[0]["afk_prefixed"].clone(),
            rows[0]["afk_headless"].clone(),
            rows[0]["afk_maybe_back_spawned"].clone(),
        ),
        (json!("afk"), json!(0), json!(1), json!(0))
    );
    // The period was not spent: a `cli` run of the same prompt still spawns.
    let real = run_seam(root.path(), &hook, &stdin);
    assert!(context(&real).is_some(), "{real:?}");
    assert_eq!(maybe_back_children(root.path(), 1), 1);
    // `CORT_WAKE_CLAIM=0` (a dispatch wrapper) under a `cli` entrypoint is the same: a new
    // period, no second child, and the row says headless.
    run_seam(root.path(), &["afk", "on", "--quote", "gone again"], "");
    let claimed = run_seam_env(root.path(), &hook, &stdin, Some("cli"), Some("0"));
    assert!(claimed.stdout.is_empty(), "{claimed:?}");
    assert_eq!(maybe_back_children(root.path(), 1), 1);
    let rows = outcomes(root.path());
    let last = rows.last().unwrap();
    assert_eq!(
        (
            last["afk_state"].clone(),
            last["afk_prefixed"].clone(),
            last["afk_headless"].clone(),
            last["afk_maybe_back_spawned"].clone(),
        ),
        (json!("afk"), json!(0), json!(1), json!(0))
    );
}

#[test]
fn renew_background_kick_records_and_clears_the_held_coordinator() {
    let root = temp();
    let repo = git_repo(root.path());
    let data = root.path().join("data");
    fs::create_dir_all(&data).unwrap();
    fs::write(
        data.join("turso-memory.json"),
        json!({"url":"https://example.test","token":"test"}).to_string(),
    )
    .unwrap();
    let ledger = cort::memory_store::Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(cort::remote::SqliteTransport::open(&root.path().join("presence.db")).unwrap()),
    )
    .unwrap();
    cort::role_store::define_with(
        &repo,
        cort::role::DefineArgs {
            role: "coordinator".into(),
            ..Default::default()
        },
        None,
        &ledger,
    )
    .unwrap();
    let identity = cort::role_store::Identity::new(Some("s1"), None, None).unwrap();
    cort::role_store::claim_with(&repo, "coordinator", &identity, None, None, &ledger).unwrap();
    let project = cort::memory_store::session_project_ids(&repo).unwrap().0;
    let renew = [
        "role",
        "renew",
        "--background",
        "--session",
        "s1",
        "--root",
        repo.to_str().unwrap(),
    ];
    run_seam(root.path(), &renew, "");
    assert!(afk_local::holds_coordinator(&data, &project, "s1"));
    cort::role_store::release_with(
        &repo,
        "coordinator",
        &identity,
        None,
        None,
        None,
        None,
        &ledger,
    )
    .unwrap();
    run_seam(root.path(), &renew, "");
    assert!(!afk_local::holds_coordinator(&data, &project, "s1"));
}

fn traces(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root.join("data/hook-inflight"))
        .map(|dir| dir.map(|entry| entry.unwrap().path()).collect())
        .unwrap_or_default()
}

/// Wait for the running hook's trace to say it reached `phase`.
fn trace_at(root: &Path, phase: &str) -> PathBuf {
    let line = format!("\n{phase}\t");
    for _ in 0..1_000 {
        if let [path] = traces(root).as_slice() {
            if fs::read_to_string(path).is_ok_and(|text| text.contains(&line)) {
                return path.clone();
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the hook never reached {phase}");
}

/// What the harness does at its limit. The killed run cannot write its row, so a later one does.
#[test]
fn a_killed_run_is_recorded_by_a_later_one_with_the_phase_it_was_in() {
    let root = temp();
    let repo = git_repo(root.path());
    let mut child = command(root.path(), "claude-code").spawn().unwrap();
    let trace = trace_at(root.path(), "stdin");
    child.kill().unwrap();
    child.wait().unwrap();

    // Too young to be called dead: it could be another session's live run.
    assert!(run(root.path(), &payload(&repo, "s1")).status.success());
    assert_eq!(outcomes(root.path()).len(), 1);
    assert_eq!(traces(root.path()), vec![trace.clone()]);

    let started = (now_ns() / 1_000_000) as i64 - 60_000;
    fs::rename(&trace, trace.with_file_name(format!("{started}-1.trace"))).unwrap();
    let out = run(root.path(), &payload(&repo, "s1"));
    assert!(out.status.success() && out.stdout.is_empty());
    let rows = outcomes(root.path());
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[2]["hook"], "unfinished");
    assert_eq!(rows[2]["phase"], "stdin");
    assert_eq!(rows[2]["harness"], "claude-code");
    let db = rusqlite::Connection::open(root.path().join("cache/usage.db")).unwrap();
    let ts: i64 = db
        .query_row(
            "SELECT ts FROM command_log WHERE args_summary LIKE '%unfinished%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ts, started, "the row belongs to when the run started");
    assert!(traces(root.path()).is_empty());
}

#[test]
fn a_slow_run_names_its_slowest_phase() {
    let root = temp();
    let repo = git_repo(root.path());
    let mut child = command(root.path(), "claude-code").spawn().unwrap();
    let mut pipe = child.stdin.take().unwrap();
    trace_at(root.path(), "stdin");
    std::thread::sleep(std::time::Duration::from_millis(1_200));
    pipe.write_all(payload(&repo, "s1").as_bytes()).unwrap();
    drop(pipe);
    assert!(child.wait().unwrap().success());
    let rows = outcomes(root.path());
    assert_eq!(rows[0]["slow_phase"], "stdin", "{rows:?}");
    assert!(rows[0]["slow_phase_ms"].as_u64().unwrap() >= 1_000);
    assert!(rows[0]["elapsed_ms"].as_u64() >= rows[0]["slow_phase_ms"].as_u64());
    assert!(traces(root.path()).is_empty());
}

/// The trace is optional: a directory that cannot hold it changes nothing else.
#[test]
fn an_unwritable_trace_directory_costs_only_the_trace() {
    let root = temp();
    let repo = git_repo(root.path());
    fs::create_dir(root.path().join("data")).unwrap();
    fs::write(root.path().join("data/hook-inflight"), "a file").unwrap();
    let out = run(root.path(), &payload(&repo, "s1"));
    assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    assert_eq!(outcomes(root.path())[0]["hook"], "no_snapshot");
}

/// A disk that stalls the writes after the answer stalls a child, not the hook: the run is past
/// its wait (`CORT_TEST_REMIND_SPENT_MS`) and the child's writes are held, yet the answer arrives
/// at once, the harness's pipes close with it, and the row lands once the child gets to it.
#[cfg(target_os = "linux")]
#[test]
fn a_stalled_write_after_the_answer_does_not_hold_the_hook() {
    let root = temp();
    let repo = git_repo(root.path());
    let data = root.path().join("data");
    seed(
        &data,
        &repo,
        now_ns(),
        vec![overdue_add(now_ns() - 2 * DAY)],
    );
    let mut child = command(root.path(), "claude-code")
        .env("CORT_TEST_REMIND_SPENT_MS", "4000")
        .env("CORT_TEST_REMIND_HOLD_MS", "3000")
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(payload(&repo, "s1").as_bytes()).unwrap();
    drop(pipe);
    let t = std::time::Instant::now();
    let out = child.wait_with_output().unwrap();
    assert!(
        t.elapsed() < std::time::Duration::from_millis(2_000),
        "the hook waited for its writes: {:?}",
        t.elapsed()
    );
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Reboot the NUC"));
    assert_eq!(
        rows_so_far(root.path()),
        0,
        "the row was written before the answer"
    );
    for _ in 0..1_000 {
        if rows_so_far(root.path()) > 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(outcomes(root.path())[0]["hook"], "shown");
    for _ in 0..200 {
        if traces(root.path()).is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        traces(root.path()).is_empty(),
        "the child finishes the trace"
    );
}

/// `hook-remind` rows readable now: none while the database or its table is still being made.
#[cfg(target_os = "linux")]
fn rows_so_far(root: &Path) -> usize {
    let path = root.join("cache/usage.db");
    if !path.exists() {
        return 0;
    }
    rusqlite::Connection::open(path)
        .and_then(|db| {
            db.query_row(
                "SELECT COUNT(*) FROM command_log WHERE command = 'hook-remind'",
                [],
                |r| r.get::<_, i64>(0),
            )
        })
        .map_or(0, |n| n as usize)
}
