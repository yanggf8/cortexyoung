//! Tests for the wake seed's storage and hooks (i19-t3): the local seed file, the `seed`
//! handoff event and its fold, and the `hook-snap` / `hook-sleep` thread layout, against the
//! in-memory Hrana remote like `wake.rs`. Transcript fixtures are the minimal redacted shapes
//! of ticket i19-t2 (full shapes live in `snap_seed.rs`).

use cort::handoff::{self, EventKind, HandoffEvent};
use cort::memory_store::{self, Ledger};
use cort::remote::{RemoteError, SqliteTransport, Transport};
use cort::seed_store;
use cort::snap_seed::{ItemKind, Note, Seed, SeedItem, MAX_SEED_BYTES};
use cort::wake::{self, SeedOpts, Source};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The zoneout stamp the fixture's [`SeedOpts`] carries (#21 z2): a fixed epoch-ns reading
/// every `hook-snap` seam writes into the local file, so a test can assert it verbatim.
const TEST_ZONEOUT_STAMP_NS: i64 = 1_800_000_000_000_000_123;

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
}

fn seed_item(kind: ItemKind, id: &str, text: &str) -> SeedItem {
    SeedItem {
        kind,
        id: id.into(),
        text: text.into(),
        fire_at_ns: None,
        output_path: None,
        zoneout_output_bytes: None,
        zoneout_output_mtime_ns: None,
    }
}

fn bg_item(id: &str, text: &str) -> SeedItem {
    seed_item(ItemKind::Background, id, text)
}

/// A `seed` event body as the database stores it, parsed the way a reader parses it.
fn seed_event(id: &str, role: &str, session: &str, at: i128, items: &[SeedItem]) -> HandoffEvent {
    let mut seed = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: items.to_vec(),
    };
    let items = seed
        .items
        .iter()
        .map(handoff::SeedDbItem::from)
        .collect::<Vec<_>>();
    seed.items.clear();
    let body = json!({
        "id": id, "kind": "seed", "role": role, "session": session,
        "items": items, "recorded_at": at.to_string(),
    });
    handoff::parse_event(&body.to_string()).unwrap()
}

/// A note as `cort zoneout` would write it (#21 §2).
fn sample_note(written_at_ns: i64) -> Note {
    Note {
        doing: Some("building the cap".into()),
        next: Some("run the gate".into()),
        promised: vec!["report back by five".into()],
        waiting: vec!["the review".into()],
        written_at_ns,
    }
}

/// A `seed` event body carrying `note` beside the db-form `items` (#21 §2.2).
fn seed_event_with_note(
    id: &str,
    role: &str,
    session: &str,
    at: i128,
    items: &[SeedItem],
    note: Option<&Note>,
) -> HandoffEvent {
    let db_items: Vec<_> = items.iter().map(handoff::SeedDbItem::from).collect();
    let mut body = json!({
        "id": id, "kind": "seed", "role": role, "session": session,
        "items": db_items, "recorded_at": at.to_string(),
    });
    if let Some(note) = note {
        body["note"] = serde_json::to_value(note).unwrap();
    }
    handoff::parse_event(&body.to_string()).unwrap()
}

fn snap_event(id: &str, role: &str, session: &str, at: i128, texts: &[&str]) -> HandoffEvent {
    let body = json!({
        "id": id, "kind": "snap", "role": role, "session": session,
        "items": texts.iter().map(|t| json!({"text": t})).collect::<Vec<_>>(),
        "recorded_at": at.to_string(),
    });
    handoff::parse_event(&body.to_string()).unwrap()
}

fn sleep_event(id: &str, role: &str, session: &str, at: i128) -> HandoffEvent {
    let body = json!({
        "id": id, "kind": "sleep", "role": role, "session": session,
        "items": [{"text": "old", "status": "unhandled"}],
        "recorded_at": at.to_string(),
    });
    handoff::parse_event(&body.to_string()).unwrap()
}

// ---------------------------------------------------------------------------------------------
// Fold rules (§3.1) and the old-binary reading
// ---------------------------------------------------------------------------------------------

#[test]
fn seed_fold_replaces_clears_on_empty_and_on_sleep_and_is_never_adoptable() {
    let s1 = seed_event(
        "1111000000000001",
        "dev",
        "s1",
        100,
        &[bg_item("t1", "background t1: one")],
    );
    let s2 = seed_event(
        "2222000000000002",
        "dev",
        "s1",
        200,
        &[bg_item("t2", "background t2: two")],
    );
    // The newest seed replaces the earlier one.
    let folded = handoff::fold(vec![s1.clone(), s2.clone()], 1_000);
    let current = handoff::current_seed(&folded, "s1").expect("a current seed");
    assert_eq!(current.event, "2222000000000002");
    assert_eq!(current.items.len(), 1);
    assert_eq!(current.items[0].id, "t2");
    assert_eq!(current.items[0].kind, ItemKind::Background);
    // Never an adoptable item, never a snap item, and no un-slept session to read as ended.
    assert!(folded.items.is_empty());
    assert!(handoff::continuation(&folded, "s1").is_none());
    let adoption = handoff::project_adoption(&folded, "s2", &handoff::Place::default(), 0);
    assert!(adoption.items.is_empty() && adoption.ended.is_empty());

    // An empty seed clears the items.
    let empty = seed_event("3333000000000003", "dev", "s1", 300, &[]);
    let folded = handoff::fold(vec![s1.clone(), s2.clone(), empty], 1_000);
    assert!(handoff::current_seed(&folded, "s1").is_none());

    // The session's sleep clears its seed too.
    let folded = handoff::fold(
        vec![
            s2.clone(),
            sleep_event("4444000000000004", "dev", "s1", 400),
        ],
        1_000,
    );
    assert!(handoff::current_seed(&folded, "s1").is_none());
    let state = &folded.sessions.iter().find(|s| s.session == "s1").unwrap();
    assert!(state.slept);

    // A seed beside a snap never enters the snap's items, and without a place the snap's
    // session reads as `not closed` (never ended), whatever the seed says.
    let snap = snap_event("5555000000000005", "dev", "s1", 500, &["real work"]);
    let folded = handoff::fold(vec![s2, snap.clone()], 1_000);
    let cont = handoff::continuation(&folded, "s1").expect("continuation");
    assert_eq!(cont.items.len(), 1);
    assert_eq!(cont.items[0].text, "real work");
    let adoption = handoff::project_adoption(&folded, "s2", &handoff::Place::default(), 0);
    assert!(adoption.ended.is_empty());
    assert_eq!(adoption.not_closed.len(), 1);
    assert_eq!(adoption.not_closed[0].session, "s1");
    // The seed still stands beside the snap for this session.
    assert_eq!(
        handoff::current_seed(&folded, "s1").unwrap().items[0].text,
        "background t2: two"
    );
}

#[test]
fn an_older_binary_reads_an_unknown_kind_as_unknown_and_changes_nothing() {
    // A kind this build does not know deserializes as `Unknown` (serde's `other`), which is
    // what an older binary makes of the `seed` kind in the database.
    let body = json!({
        "id": "9999000000000009", "kind": "seed",
        "role": "dev", "session": "s1",
        "items": [{"kind": "background", "id": "t1", "text": "background t1: x"}],
        "recorded_at": "100",
    });
    // Today `seed` is known; the unknown reading is pinned with a kind no build knows, and
    // with a hand-built `Unknown` carrying a seed's fields -- both must change nothing.
    let future = json!({
        "id": "9999000000000009", "kind": "futurekind",
        "role": "dev", "session": "s1",
        "items": [{"kind": "background", "id": "t1", "text": "background t1: x"}],
        "recorded_at": "100",
    });
    let event = handoff::parse_event(&future.to_string()).unwrap();
    assert_eq!(event.kind, EventKind::Unknown);
    let folded = handoff::fold(vec![event], 1_000);
    assert!(folded.items.is_empty());
    assert!(folded.sessions.is_empty());
    assert_eq!(folded.unknown_events.len(), 1);

    let mut hand = seed_event(
        "9999000000000009",
        "dev",
        "s1",
        100,
        &[bg_item("t1", "background t1: x")],
    );
    hand.kind = EventKind::Unknown;
    let folded = handoff::fold(vec![hand], 1_000);
    assert!(folded.items.is_empty());
    assert!(folded.sessions.is_empty());
    assert!(handoff::current_seed(&folded, "s1").is_none());
    let _ = body;
}

#[test]
fn seed_event_body_round_trips_through_parse_as_db_items() {
    // The stored body carries `items` in the db form (kind/id/text/fire_at_ns, no path), and
    // `parse_event` reads them back as seed items, not snap items.
    let event = seed_event(
        "1111000000000001",
        "dev",
        "s1",
        100,
        &[seed_item(ItemKind::Wakeup, "w1", "wake-up at 10:00: soon")],
    );
    assert_eq!(event.kind, EventKind::Seed);
    assert!(event.items.is_none());
    let items = event.seed_items.expect("seed items");
    assert_eq!(items[0].kind, ItemKind::Wakeup);
    assert_eq!(items[0].id, "w1");
    // A seed without role or session is refused like a snap.
    let bad = json!({"id": "1111000000000002", "kind": "seed", "recorded_at": "1"});
    assert!(handoff::parse_event(&bad.to_string()).is_err());
}

#[test]
fn a_note_only_seed_event_keeps_the_current_seed() {
    let with_items = seed_event(
        "1111000000000001",
        "dev",
        "s1",
        100,
        &[bg_item("t1", "background t1: one")],
    );
    // A seed with a note and no items replaces the earlier seed but does not clear the
    // current seed: the note alone keeps it (#21 §2.2).
    let note_only = seed_event_with_note(
        "2222000000000002",
        "dev",
        "s1",
        200,
        &[],
        Some(&sample_note(200)),
    );
    let folded = handoff::fold(vec![with_items, note_only], 1_000);
    let current = handoff::current_seed(&folded, "s1").expect("a note alone keeps the seed");
    assert_eq!(current.event, "2222000000000002");
    assert!(current.items.is_empty());
    assert_eq!(current.note, Some(sample_note(200)));
}

#[test]
fn an_empty_seed_event_clears_a_note_only_current_seed() {
    let note_only = seed_event_with_note(
        "1111000000000001",
        "dev",
        "s1",
        100,
        &[],
        Some(&sample_note(100)),
    );
    // Neither items nor a note: the latest seed clears the current seed outright.
    let empty = seed_event("2222000000000002", "dev", "s1", 200, &[]);
    let folded = handoff::fold(vec![note_only, empty], 1_000);
    assert!(handoff::current_seed(&folded, "s1").is_none());
}

#[test]
fn an_older_shape_seed_body_items_only_still_decodes() {
    // No `note` key at all, as an older cort wrote it: it decodes as a seed with no note.
    let event = seed_event(
        "1111000000000001",
        "dev",
        "s1",
        100,
        &[bg_item("t1", "background t1: one")],
    );
    assert_eq!(event.kind, EventKind::Seed);
    assert_eq!(event.note, None);
    let folded = handoff::fold(vec![event], 1_000);
    let current = handoff::current_seed(&folded, "s1").expect("current seed");
    assert_eq!(current.note, None);
    assert_eq!(current.items.len(), 1);
}

#[test]
fn a_seed_event_whose_note_does_not_decode_is_unknown_and_changes_nothing() {
    let good = seed_event(
        "1111000000000001",
        "dev",
        "s1",
        100,
        &[bg_item("t1", "background t1: one")],
    );
    // The items are well-formed; the note is not (`doing` must be a string).
    let body = json!({
        "id": "2222000000000002", "kind": "seed", "role": "dev", "session": "s1",
        "items": [{"kind": "background", "id": "t2", "text": "background t2: two"}],
        "note": {"doing": 123, "written_at_ns": 5},
        "recorded_at": "200",
    });
    let bad = handoff::parse_event(&body.to_string()).unwrap();
    assert_eq!(bad.kind, EventKind::Unknown);
    // Folded after the good seed it neither replaces nor clears it -- the `Unknown` reading.
    let folded = handoff::fold(vec![good, bad], 1_000);
    let current = handoff::current_seed(&folded, "s1").expect("the good seed stands");
    assert_eq!(current.event, "1111000000000001");
    assert_eq!(current.items[0].id, "t1");
    assert_eq!(folded.unknown_events.len(), 1);
}

#[test]
fn a_note_key_of_any_shape_on_another_kind_never_fails_its_parse() {
    // `note` is decoded only by the seed re-read: on a snap (or any other kind) a `note` key,
    // whatever its shape, is ignored rather than failing the typed parse and the whole read.
    let body = json!({
        "id": "3333000000000003", "kind": "snap", "role": "dev", "session": "s1",
        "items": [{"text": "one"}],
        "note": {"doing": 123},
        "recorded_at": "300",
    });
    let event = handoff::parse_event(&body.to_string()).expect("a snap with a stray note parses");
    assert_eq!(event.kind, EventKind::Snap);
    assert_eq!(event.note, None);
}

// ---------------------------------------------------------------------------------------------
// Local seed file (§3.1) and the transcript window (§3.3)
// ---------------------------------------------------------------------------------------------

#[test]
fn seed_file_modes_symlink_refusal_and_round_trip() {
    let base = tempfile::tempdir().unwrap();
    let mut seed = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: work")],
    };
    seed.items[0].output_path = Some("/tmp/out-1".into());
    assert_eq!(
        seed_store::write_seed(base.path(), "s1", &mut seed).unwrap(),
        0
    );
    let path = seed_store::seed_path(base.path(), "s1");
    assert!(path.parent().unwrap().ends_with("seeds"));
    let (read, bytes) = seed_store::read_seed(base.path(), "s1").expect("round trip");
    assert_eq!(read.items[0].output_path.as_deref(), Some("/tmp/out-1"));
    assert!(!bytes.is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // A symlink at the target is refused before writing, and reads as no local file.
    let f = tempfile::tempdir().unwrap();
    let dir = seed_store::seed_dir(f.path());
    fs::create_dir_all(&dir).unwrap();
    let elsewhere = f.path().join("elsewhere");
    fs::write(&elsewhere, "{}").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&elsewhere, seed_store::seed_path(f.path(), "s1")).unwrap();
    #[cfg(unix)]
    {
        let mut seed = Seed::default();
        assert!(seed_store::write_seed(f.path(), "s1", &mut seed)
            .unwrap_err()
            .contains("symlink"));
        assert!(seed_store::read_seed(f.path(), "s1").is_none());
    }
}

#[test]
fn seed_file_write_cleans_tmp_leftovers_and_old_seed_files_and_caps_at_64_kib() {
    let base = tempfile::tempdir().unwrap();
    let dir = seed_store::seed_dir(base.path());
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(".tmp.4242.7.tmp"), "leftover").unwrap();
    fs::write(dir.join("stale.tmp"), "leftover").unwrap();
    // A fresh `.tmp` may be a live writer's temp file (not yet renamed): a write must keep
    // it. Only `.tmp` files older than 60 s are cleaned (see the old-tmp assertions below,
    // aged before the write).
    let fresh_tmp = dir.join(".tmp.7777.8.tmp");
    fs::write(&fresh_tmp, "live").unwrap();
    let old_seed = dir.join("0".repeat(64) + ".json");
    fs::write(&old_seed, "{}").unwrap();
    {
        // Eight days ago: past the 7-day cleanup. The two `.tmp` leftovers are aged 120 s:
        // past the 60 s `.tmp` cleanup age (a watchdog leftover), unlike the fresh one. Set
        // through std, not `touch -d @<epoch>`, which BSD touch (macOS) does not accept.
        let age = |path: &std::path::Path, secs: u64| {
            let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        };
        age(&old_seed, 8 * 86_400);
        for tmp in [dir.join(".tmp.4242.7.tmp"), dir.join("stale.tmp")] {
            age(&tmp, 120);
        }
    }
    let fresh_seed = dir.join("1".repeat(64) + ".json");
    fs::write(&fresh_seed, "{}").unwrap();

    // The 64 KiB cap drops the oldest items first and counts them.
    let mut seed = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: (0..300)
            .map(|n| {
                bg_item(
                    &format!("t{n}"),
                    &format!("background t{n}: {}", "x".repeat(280)),
                )
            })
            .collect(),
    };
    let dropped = seed_store::write_seed(base.path(), "s1", &mut seed).unwrap();
    assert!(dropped > 0, "the cap must drop");
    let (_, bytes) = seed_store::read_seed(base.path(), "s1").unwrap();
    assert!(bytes.len() <= MAX_SEED_BYTES, "{} bytes", bytes.len());
    assert_eq!(seed.items.len() + dropped, 300);

    // The write removed the aged leftovers and the old seed file, kept the fresh other seed
    // -- and kept the fresh `.tmp`, which may be a live writer's temp.
    assert!(!dir.join(".tmp.4242.7.tmp").exists());
    assert!(!dir.join("stale.tmp").exists());
    assert!(
        fresh_tmp.exists(),
        "a fresh .tmp is a live writer's temp: kept"
    );
    #[cfg(unix)]
    assert!(
        !old_seed.exists(),
        "a seed file older than 7 days is removed"
    );
    assert!(fresh_seed.exists());
}

#[test]
fn seed_file_write_cap_never_drops_the_note() {
    // Through `seed_store::write_seed` (the 64 KiB cap): items go first, oldest first, and
    // the note rides through untouched (#21 §2.2).
    let base = tempfile::tempdir().unwrap();
    let note = sample_note(300);
    let mut seed = Seed {
        ended: Vec::new(),
        note: Some(note.clone()),
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: (0..300)
            .map(|n| {
                bg_item(
                    &format!("t{n}"),
                    &format!("background t{n}: {}", "x".repeat(280)),
                )
            })
            .collect(),
    };
    let dropped = seed_store::write_seed(base.path(), "s1", &mut seed).unwrap();
    assert!(dropped > 0, "the cap must drop items");
    let (read, bytes) = seed_store::read_seed(base.path(), "s1").unwrap();
    assert!(bytes.len() <= MAX_SEED_BYTES, "{} bytes", bytes.len());
    assert_eq!(read.note, Some(note));
    assert!(
        !read.items.iter().any(|item| item.id == "t0"),
        "oldest first"
    );
    assert_eq!(read.items.len() + dropped, 300);
}

#[test]
fn remove_if_unchanged_keeps_a_newer_file() {
    let base = tempfile::tempdir().unwrap();
    let mut seed = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: one")],
    };
    seed_store::write_seed(base.path(), "s1", &mut seed).unwrap();
    let (_, bytes) = seed_store::read_seed(base.path(), "s1").unwrap();
    // A later write lands before the removal is attempted.
    let mut newer = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t2", "background t2: two")],
    };
    seed_store::write_seed(base.path(), "s1", &mut newer).unwrap();
    assert!(!seed_store::remove_if_unchanged(base.path(), "s1", &bytes));
    let (kept, _) = seed_store::read_seed(base.path(), "s1").unwrap();
    assert_eq!(kept.items[0].id, "t2");
    // With the current bytes it removes.
    let (_, current) = seed_store::read_seed(base.path(), "s1").unwrap();
    assert!(seed_store::remove_if_unchanged(base.path(), "s1", &current));
    assert!(seed_store::read_seed(base.path(), "s1").is_none());
}

fn bg_start_line(tool_use_id: &str, description: &str) -> String {
    json!({
        "type": "assistant",
        "message": {"content": [{
            "type": "tool_use", "id": tool_use_id, "name": "Bash",
            "input": {"command": "sleep 9", "run_in_background": true, "description": description}
        }]},
    })
    .to_string()
}

fn bg_result_line(tool_use_id: &str, task_id: &str, output_path: &str) -> String {
    json!({
        "type": "user",
        "message": {"content": [{
            "type": "tool_result", "tool_use_id": tool_use_id, "content": "ok"
        }]},
        "toolUseResult": {"backgroundTaskId": task_id, "backgroundOutputPath": output_path},
    })
    .to_string()
}

fn bg_pair(tool_use_id: &str, task_id: &str, description: &str) -> String {
    format!(
        "{}\n{}\n",
        bg_start_line(tool_use_id, description),
        bg_result_line(tool_use_id, task_id, "/tmp/secret-out")
    )
}

#[test]
fn window_reads_last_lines_skips_partial_and_refuses_non_regular() {
    let base = tempfile::tempdir().unwrap();
    let transcript = base.path().join("t.jsonl");
    // One line longer than the window, then the real lines: the seek lands inside the long
    // line and the partial first line is skipped.
    let mut body = "x".repeat((17 * 1024 * 1024) as usize);
    body.push('\n');
    body.push_str(&bg_pair("u1", "task1", "first job"));
    fs::write(&transcript, body).unwrap();
    let read = seed_store::read_window(
        Some(transcript.to_str().unwrap()),
        Instant::now(),
        Duration::from_secs(30),
    );
    assert!(!read.no_transcript && !read.gave_up);
    assert_eq!(read.lines.len(), 2, "the partial long line is skipped");
    assert!(read.lines[0].contains("task1") || read.lines[0].contains("u1"));

    // A zero bound gives up at once, keeping nothing.
    let read = seed_store::read_window(
        Some(transcript.to_str().unwrap()),
        Instant::now(),
        Duration::ZERO,
    );
    assert!(read.gave_up);
    assert!(read.lines.is_empty());

    // Missing and symlinked transcripts are no transcript.
    assert!(
        seed_store::read_window(
            Some(base.path().join("missing").to_str().unwrap()),
            Instant::now(),
            Duration::from_secs(5),
        )
        .no_transcript
    );
    #[cfg(unix)]
    {
        let link = base.path().join("link.jsonl");
        std::os::unix::fs::symlink(&transcript, &link).unwrap();
        assert!(
            seed_store::read_window(
                Some(link.to_str().unwrap()),
                Instant::now(),
                Duration::from_secs(5),
            )
            .no_transcript
        );
    }
    assert!(seed_store::read_window(None, Instant::now(), Duration::from_secs(5)).no_transcript);
}

// ---------------------------------------------------------------------------------------------
// Fixture against the in-memory remote (as in wake.rs)
// ---------------------------------------------------------------------------------------------

struct Fixture {
    _temp: tempfile::TempDir,
    ledger: Ledger,
    inner: Arc<SqliteTransport>,
    host: String,
    seed_base: PathBuf,
}

fn git_origin(root: &Path, name: &str) {
    for args in [
        vec!["init"],
        vec![
            "remote",
            "add",
            "origin",
            &format!("https://example.test/{name}.git"),
        ],
    ] {
        assert!(Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap()
            .status
            .success());
    }
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        git_origin(temp.path(), "seed");
        let inner = Arc::new(SqliteTransport::new().unwrap());
        struct Shared(Arc<SqliteTransport>);
        impl Transport for Shared {
            fn post(
                &self,
                url: &str,
                body: &[u8],
                headers: &[(&str, &str)],
            ) -> Result<Vec<u8>, cort::remote::RemoteError> {
                self.0.post(url, body, headers)
            }
        }
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(Shared(inner.clone())),
        )
        .unwrap();
        cort::handoff_store::list_with(temp.path(), None, true, &ledger).unwrap();
        let host = cort::measure::host_name();
        let seed_base = temp.path().join("seedbase");
        Fixture {
            _temp: temp,
            ledger,
            inner,
            host,
            seed_base,
        }
    }

    fn root(&self) -> &Path {
        self._temp.path()
    }

    fn sql(&self, sql: &str) -> Vec<Value> {
        let body =
            json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
                .to_string();
        let response = self
            .inner
            .post("https://example.test", body.as_bytes(), &[])
            .unwrap();
        let value: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(value["results"][0]["type"], "ok", "{value}");
        value["results"][0]["response"]["result"]["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn insert_handoff(&self, event_id: &str, body: &Value) {
        let project = memory_store::project(self.root()).unwrap();
        self.sql(&format!(
            "INSERT INTO project_handoffs VALUES ('{project}', '{event_id}', '{}')",
            body.to_string().replace('\'', "''")
        ));
    }

    /// A live lease as an older cort wrote it.
    fn old_lease(&self, session: &str) {
        let project = memory_store::project(self.root()).unwrap();
        let body = json!({
            "id": "bbbb000000000001", "kind": "claim", "role": "ops", "session": session,
            "host": self.host, "model": "glm-5.3", "account": "a",
            "recorded_at": now_ns().to_string(),
        });
        self.sql(&format!(
            "INSERT INTO project_roles VALUES ('{project}', 'bbbb000000000001', '{}')",
            body.to_string().replace('\'', "''")
        ));
    }

    /// Nothing renewed, released or added a role row beside [`Fixture::old_lease`]'s.
    fn assert_only_the_old_lease(&self, session: &str) {
        let rows = self.sql("SELECT body FROM project_roles");
        assert_eq!(rows.len(), 1);
        let body: Value = serde_json::from_str(rows[0][0]["value"].as_str().unwrap()).unwrap();
        assert_eq!(body["kind"], "claim", "{body}");
        assert_eq!(body["session"], session, "{body}");
    }

    fn events(&self) -> Vec<HandoffEvent> {
        cort::handoff_store::read_events_with(
            &self.ledger,
            &memory_store::project(self.root()).unwrap(),
        )
        .unwrap()
    }

    fn snap(&self, session: &str, texts: &[&str]) {
        cort::handoff_store::snap_with(
            self.root(),
            cort::handoff_store::SnapArgs {
                session: session.into(),
                items: texts
                    .iter()
                    .map(|t| cort::handoff::HandoffItem {
                        text: t.to_string(),
                        probe: None,
                        until: None,
                        status: None,
                        why: None,
                        origin: None,
                    })
                    .collect(),
                harness: None,
            },
            &self.ledger,
            &cort::handoff::Place::default(),
        )
        .unwrap();
    }

    fn opts(&self, transcript: Option<PathBuf>, trigger: Option<&str>) -> SeedOpts {
        SeedOpts {
            transcript_path: transcript.map(|p| p.to_string_lossy().into_owned()),
            trigger: trigger.map(str::to_string),
            zoned_out_at_ns: Some(TEST_ZONEOUT_STAMP_NS),
            base_dir: self.seed_base.clone(),
        }
    }

    fn write_transcript(&self, name: &str, body: &str) -> PathBuf {
        let path = self.root().join(name);
        fs::write(&path, body).unwrap();
        path
    }

    fn local_seed(&self, session: &str) -> Option<Seed> {
        seed_store::read_seed(&self.seed_base, session).map(|(seed, _)| seed)
    }
}

// ---------------------------------------------------------------------------------------------
// hook-snap (§3.5, §13.7)
// ---------------------------------------------------------------------------------------------

#[test]
fn hook_snap_with_local_file_applies_window_and_writes_event_in_snap_pipeline() {
    let f = Fixture::new();
    // A db seed from another machine must NOT leak in when the local file is present.
    f.insert_handoff(
        "aaaa000000000001",
        &json!({
            "id": "aaaa000000000001", "kind": "seed", "role": "dev", "session": "s1",
            "items": [{"kind": "background", "id": "dbtask", "text": "background dbtask: db"}],
            "recorded_at": now_ns().to_string(),
        }),
    );
    // The local file holds a carried task; the window starts a second one.
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("local1", "background local1: carried")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u1", "local2", "fresh job"));

    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(Some(transcript), Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(
        res.outcome, "noop",
        "no snap item was due; only the seed landed"
    );
    let counts = res.seed.expect("seed counts");
    assert_eq!(counts.seeded, 1);
    assert_eq!(counts.trigger.as_deref(), Some("manual"));
    assert_eq!(counts.row_fields()["trigger"], "manual");
    assert!(!counts.row_fields().to_string().contains("fresh job"));

    // The local file now holds both, and the db seed event carries the db form (no path).
    let local = f.local_seed("s1").expect("local seed");
    let ids: Vec<&str> = local.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["local1", "local2"], "{local:?}");
    assert_eq!(
        local.items[1].output_path.as_deref(),
        Some("/tmp/secret-out")
    );
    let events = f.events();
    let seed_events: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::Seed)
        .collect();
    // The seed event inserted above plus the one this hook wrote beside the (absent) snap.
    assert_eq!(seed_events.len(), 2);
    let folded = handoff::fold(events.clone(), now_ns());
    let current = handoff::current_seed(&folded, "s1").unwrap();
    let texts: Vec<&str> = current.items.iter().map(|i| i.text.as_str()).collect();
    assert!(texts.iter().any(|t| t.contains("carried")));
    assert!(texts.iter().any(|t| t.contains("fresh job")));
    assert!(!texts.iter().any(|t| t.contains("dbtask")), "{texts:?}");
    // The stored body never carries the output path.
    let bodies = f.sql("SELECT body FROM project_handoffs WHERE body LIKE '%\"seed\"%'");
    assert!(!bodies[0][0]["value"]
        .as_str()
        .unwrap()
        .contains("/tmp/secret-out"));
}

#[test]
fn hook_snap_without_local_file_uses_the_db_seed_as_previous() {
    let f = Fixture::new();
    f.insert_handoff(
        "aaaa000000000001",
        &json!({
            "id": "aaaa000000000001", "kind": "seed", "role": "dev", "session": "s1",
            "items": [{"kind": "background", "id": "dbtask", "text": "background dbtask: db work"}],
            "recorded_at": (now_ns() - 60_000_000_000).to_string(),
        }),
    );
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u1", "local2", "fresh job"));
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(Some(transcript), Some("auto")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.seed.unwrap().seeded, 1);
    let local = f
        .local_seed("s1")
        .expect("main thread wrote the local file");
    let ids: Vec<&str> = local.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["dbtask", "local2"], "{local:?}");
    assert!(
        local.items[0].output_path.is_none(),
        "a db seed has no path"
    );
}

#[test]
fn hook_snap_without_local_file_restores_the_database_note_into_the_local_seed() {
    // `db_seed` carries the note (#21 §2.2): with no local file the window is applied to the
    // database seed, and `apply` keeps its note in the local file the main thread writes.
    let f = Fixture::new();
    let db_note = sample_note(500);
    f.insert_handoff(
        "aaaa000000000001",
        &json!({
            "id": "aaaa000000000001", "kind": "seed", "role": "dev", "session": "s1",
            "items": [{"kind": "background", "id": "dbtask", "text": "background dbtask: db work"}],
            "note": serde_json::to_value(&db_note).unwrap(),
            "recorded_at": (now_ns() - 60_000_000_000).to_string(),
        }),
    );
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u1", "local2", "fresh job"));
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(Some(transcript), Some("auto")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.seed.unwrap().seeded, 1);
    let local = f
        .local_seed("s1")
        .expect("main thread wrote the local file");
    assert_eq!(local.note, Some(db_note));
    // The note is that project's, on whichever machine it is restored.
    assert_eq!(local.project, memory_store::project(f.root()).ok());
    assert_eq!(
        local
            .items
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>(),
        ["dbtask", "local2"]
    );
}

#[test]
fn hook_snap_role_less_writes_its_seed_event_and_the_local_file() {
    let f = Fixture::new();
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u1", "task1", "worker job"));
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s-none",
        "claude-code",
        &f.opts(Some(transcript), Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    // #41: a role-less session writes its seed event with `(none)` -- the note and the
    // seed are the handover, whatever the role. No snap was due (nothing to carry
    // forward), so the snap outcome stays `noop`.
    assert_eq!(res.outcome, "noop");
    let events = f.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::Seed);
    assert_eq!(events[0].role.as_deref(), Some(cort::handoff::NO_ROLE));
    let local = f.local_seed("s-none").expect("local seed only");
    assert_eq!(local.items.len(), 1);
    assert!(local.items[0].text.contains("worker job"));
}

#[test]
fn hook_snap_empty_seed_is_written_to_clear_a_previous_one() {
    let f = Fixture::new();
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("task1", "background task1: doomed")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    // The window ends the carried task (TaskStop): nothing remains.
    let stop = json!({
        "type": "assistant",
        "message": {"content": [{
            "type": "tool_use", "id": "u9", "name": "TaskStop",
            "input": {"task_id": "task1"}
        }]},
    })
    .to_string();
    let transcript = f.write_transcript("t.jsonl", &format!("{stop}\n"));
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(Some(transcript), None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "noop");
    let events = f.events();
    let folded = handoff::fold(events, now_ns());
    assert!(
        handoff::current_seed(&folded, "s1").is_none(),
        "the empty seed clears the previous items"
    );
    assert_eq!(f.local_seed("s1").unwrap().items.len(), 0);
}

#[test]
fn hook_snap_writes_no_seed_event_when_seed_and_previous_are_both_empty() {
    let f = Fixture::new();
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(None, Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "noop");
    assert!(
        f.events().iter().all(|e| e.kind != EventKind::Seed),
        "no seed event when nothing was ever seeded"
    );
    // The local file still exists (empty), so the next compact reads a present local seed.
    assert_eq!(f.local_seed("s1").unwrap().items.len(), 0);
}

#[test]
fn hook_snap_no_transcript_carries_previous_seed_and_counts_it() {
    let f = Fixture::new();
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("task1", "background task1: carried")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(None, Some("auto")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    let counts = res.seed.unwrap();
    assert!(counts.seed_no_transcript);
    assert_eq!(counts.seeded, 0);
    // The carried seed is re-published as an event for the role.
    let folded = handoff::fold(f.events(), now_ns());
    assert!(handoff::current_seed(&folded, "s1").is_some());
}

// ---------------------------------------------------------------------------------------------
// hook-snap capture stamp (#21 z2, §3.1/§5): one test per local writer. The `settle_seed_error`
// writer is covered by the binary tests below (it is only reached on the real hook's early
// returns); `spawn_seed`'s thread and `finalize_seed` are covered here.
// ---------------------------------------------------------------------------------------------

/// The mtime of `path` in the form the stamp stores it.
fn mtime_ns(path: &Path) -> i64 {
    let modified = fs::symlink_metadata(path)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap();
    i64::try_from(modified.as_nanos()).unwrap()
}

#[test]
fn hook_snap_spawn_thread_stamps_the_local_file_it_writes() {
    let f = Fixture::new();
    let out_file = f.root().join("worker.out");
    fs::write(&out_file, "hello").unwrap();
    let out_dir = f.root().join("worker-dir");
    fs::create_dir(&out_dir).unwrap();
    let missing = f.root().join("no-such.out");
    let mut carried = bg_item("carried-file", "background carried-file: real");
    carried.output_path = Some(out_file.to_string_lossy().into_owned());
    carried.zoneout_output_bytes = Some(999);
    carried.zoneout_output_mtime_ns = Some(999);
    let mut carried_dir = bg_item("carried-dir", "background carried-dir: dir");
    carried_dir.output_path = Some(out_dir.to_string_lossy().into_owned());
    carried_dir.zoneout_output_bytes = Some(999);
    carried_dir.zoneout_output_mtime_ns = Some(999);
    let mut carried_missing = bg_item("carried-missing", "background carried-missing: gone");
    carried_missing.output_path = Some(missing.to_string_lossy().into_owned());
    // A symlink to a regular file: `symlink_metadata` sees the link itself (not a file), so
    // neither baseline is stored -- following it (`metadata`) would stamp the target.
    let out_link = f.root().join("worker-link.out");
    std::os::unix::fs::symlink(&out_file, &out_link).unwrap();
    let mut carried_link = bg_item("carried-link", "background carried-link: link");
    carried_link.output_path = Some(out_link.to_string_lossy().into_owned());
    carried_link.zoneout_output_bytes = Some(999);
    carried_link.zoneout_output_mtime_ns = Some(999);
    let mut wakeup = seed_item(ItemKind::Wakeup, "wake1", "wake-up at 23:59");
    wakeup.fire_at_ns = Some((now_ns() + 3_600_000_000_000) as i64);
    wakeup.output_path = Some(out_file.to_string_lossy().into_owned());
    let mut prev = Seed {
        items: vec![carried, carried_dir, carried_missing, carried_link, wakeup],
        ..Seed::default()
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let transcript = f.write_transcript("t.jsonl", "");
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(Some(transcript.clone()), Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    let counts = res.seed.expect("seed counts");
    assert!(
        counts.row_fields().get("note").is_none(),
        "hook-snap row only"
    );
    assert!(counts.row_fields().get("summary_bytes").is_none());
    let local = f
        .local_seed("s1")
        .expect("the spawn thread wrote the local file");
    assert_eq!(local.zoned_out_at_ns, Some(TEST_ZONEOUT_STAMP_NS));
    assert_eq!(
        local.transcript_path.as_deref(),
        Some(transcript.to_string_lossy().as_ref())
    );
    let by_id = |id: &str| local.items.iter().find(|i| i.id == id).unwrap();
    let file_item = by_id("carried-file");
    assert_eq!(
        file_item.zoneout_output_bytes,
        Some(5),
        "recomputed, not the stale 999"
    );
    assert_eq!(file_item.zoneout_output_mtime_ns, Some(mtime_ns(&out_file)));
    for id in ["carried-dir", "carried-missing", "carried-link"] {
        let item = by_id(id);
        assert_eq!(
            item.zoneout_output_bytes, None,
            "{id}: a directory/missing/symlink path stores neither"
        );
        assert_eq!(item.zoneout_output_mtime_ns, None, "{id}");
    }
    // Baselines are for background items only.
    let wakeup_item = by_id("wake1");
    assert_eq!(wakeup_item.zoneout_output_bytes, None);
    assert_eq!(wakeup_item.zoneout_output_mtime_ns, None);
}

#[test]
fn hook_snap_finalize_stamps_the_local_file_it_writes() {
    let f = Fixture::new();
    // No local file: the main thread's `finalize_seed` builds the seed from the window and
    // writes the file, so it is that writer that must stamp.
    let out_file = f.root().join("fresh.out");
    fs::write(&out_file, "1234567").unwrap();
    let body = format!(
        "{}\n{}\n",
        bg_start_line("u1", "fresh job"),
        bg_result_line("u1", "task1", &out_file.to_string_lossy())
    );
    let transcript = f.write_transcript("t.jsonl", &body);
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(Some(transcript.clone()), Some("auto")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.seed.unwrap().seeded, 1);
    let local = f.local_seed("s1").expect("finalize wrote the local file");
    assert_eq!(local.zoned_out_at_ns, Some(TEST_ZONEOUT_STAMP_NS));
    assert_eq!(
        local.transcript_path.as_deref(),
        Some(transcript.to_string_lossy().as_ref())
    );
    assert_eq!(local.items.len(), 1);
    assert_eq!(local.items[0].zoneout_output_bytes, Some(7));
    assert_eq!(
        local.items[0].zoneout_output_mtime_ns,
        Some(mtime_ns(&out_file))
    );
}

// ---------------------------------------------------------------------------------------------
// hook-snap and the note (#21 §2.2): note-only, cleared, and field-wise fallback.
// ---------------------------------------------------------------------------------------------

#[test]
fn hook_snap_note_only_seed_writes_its_event() {
    let f = Fixture::new();
    // No items at all, only a note: the resolved note differs from the (absent) database
    // note, so the seed event is due and carries the note.
    let note = sample_note(1_000);
    let mut prev = Seed {
        items: vec![],
        note: Some(note.clone()),
        ..Seed::default()
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(None, Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "noop", "only the seed landed");
    let events = f.events();
    let seed_events: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::Seed)
        .collect();
    assert_eq!(seed_events.len(), 1);
    assert_eq!(seed_events[0].note, Some(note.clone()));
    let folded = handoff::fold(events, now_ns());
    let current = handoff::current_seed(&folded, "s1").expect("note-only seed stands");
    assert!(current.items.is_empty());
    assert_eq!(current.note, Some(note));
    // The stored body carries the note and neither a path nor a capture field.
    let bodies = f.sql("SELECT body FROM project_handoffs WHERE body LIKE '%\"seed\"%'");
    let body = bodies[0][0]["value"].as_str().unwrap();
    assert!(body.contains("\"note\""), "{body}");
    assert!(!body.contains("transcript_path"), "{body}");
    assert!(!body.contains("zoned_out_at_ns"), "{body}");
    assert!(!body.contains("output_path"), "{body}");
}

#[test]
fn hook_snap_cleared_note_writes_the_clearing_event() {
    let f = Fixture::new();
    // The database seed carries a note (and an item) from an earlier compact.
    let db_note = sample_note(500);
    f.insert_handoff(
        "aaaa000000000001",
        &json!({
            "id": "aaaa000000000001", "kind": "seed", "role": "dev", "session": "s1",
            "items": [{"kind": "background", "id": "dbtask", "text": "background dbtask: db"}],
            "note": serde_json::to_value(&db_note).unwrap(),
            "recorded_at": (now_ns() - 60_000_000_000).to_string(),
        }),
    );
    // The local file was explicitly cleared (`cort zoneout --clear`): no note, a clear
    // stamp, and no items. The resolved note (none) differs from the database note, so the
    // seed event is due even though items and the previous local seed are both empty.
    let mut prev = Seed {
        items: vec![],
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: Some(900),
        project: None,
        ended: Vec::new(),
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(None, Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "noop", "only the seed landed");
    let events = f.events();
    let seed_events: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::Seed)
        .collect();
    assert_eq!(
        seed_events.len(),
        2,
        "the inserted seed plus the clearing seed"
    );
    // The event this hook wrote (the inserted one's id is known) carries no note.
    let written = seed_events
        .iter()
        .find(|e| e.id != "aaaa000000000001")
        .expect("the clearing seed event");
    assert_eq!(written.note, None, "the clearing event carries no note");
    // Neither items nor a note in the newest seed: the fold's current seed is cleared.
    let folded = handoff::fold(events, now_ns());
    assert!(
        handoff::current_seed(&folded, "s1").is_none(),
        "the database note is cleared"
    );
    // `apply` kept the clear stamp in the rewritten local file, so the database note stays
    // hidden on every later read.
    let local = f.local_seed("s1").expect("local seed");
    assert_eq!(local.note, None);
    assert_eq!(local.note_cleared_at_ns, Some(900));
    assert_eq!(
        cort::snap_seed::resolve_note(Some(&local), Some(&db_note)),
        None
    );
}

#[test]
fn hook_snap_noteless_local_file_neither_clears_nor_drops_the_database_note() {
    let f = Fixture::new();
    let db_note = sample_note(500);
    f.insert_handoff(
        "aaaa000000000001",
        &json!({
            "id": "aaaa000000000001", "kind": "seed", "role": "dev", "session": "s1",
            "items": [{"kind": "background", "id": "dbtask", "text": "background dbtask: db"}],
            "note": serde_json::to_value(&db_note).unwrap(),
            "recorded_at": (now_ns() - 60_000_000_000).to_string(),
        }),
    );
    // The local file merely lacks a note (no note, no clear stamp -- the settle path writes
    // such a file) and holds one carried item, so a seed event is due for the item. It must
    // not clear the database note: the event carries the resolved (database) note.
    let mut prev = Seed {
        items: vec![bg_item("local1", "background local1: carried")],
        ..Seed::default()
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(None, Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "noop", "only the seed landed");
    let events = f.events();
    let seed_events: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::Seed)
        .collect();
    assert_eq!(
        seed_events.len(),
        2,
        "the inserted seed plus this hook's seed"
    );
    // The event this hook wrote (the inserted one's id is known) carries the database note.
    let written = seed_events
        .iter()
        .find(|e| e.id != "aaaa000000000001")
        .expect("this hook's seed event");
    assert_eq!(
        written.note,
        Some(db_note.clone()),
        "the event carries the database note, it does not clear it"
    );
    let folded = handoff::fold(events, now_ns());
    let current = handoff::current_seed(&folded, "s1").expect("current seed");
    assert_eq!(current.note, Some(db_note));
    assert_eq!(current.items.len(), 1);
    assert_eq!(current.items[0].id, "local1");
}

// ---------------------------------------------------------------------------------------------
// hook-sleep hand-over (§6, §13.8-13.9)
// ---------------------------------------------------------------------------------------------

#[test]
fn hook_sleep_hands_over_seed_items_deduped_by_text_beside_snap_items() {
    let f = Fixture::new();
    // The snap item that equals a seed item (below) keeps its probe/until: the seed copy is
    // dropped by text, so the handed-over item must be the snap's, probe and all.
    cort::handoff_store::snap_with(
        f.root(),
        cort::handoff_store::SnapArgs {
            session: "s1".into(),
            items: vec![
                cort::handoff::HandoffItem {
                    text: "background t1: shared".into(),
                    probe: Some("test -f /tmp/seed-probe-sentinel".into()),
                    until: Some("2999-01-01".into()),
                    status: None,
                    why: None,
                    origin: None,
                },
                cort::handoff::HandoffItem {
                    text: "snap only".into(),
                    probe: None,
                    until: None,
                    status: None,
                    why: None,
                    origin: None,
                },
            ],
            harness: None,
        },
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![
            bg_item("t1", "background t1: shared"),
            bg_item("t2", "background t2: seeded"),
        ],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let res = wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "slept");
    let sleeps: Vec<_> = f
        .events()
        .into_iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .collect();
    assert_eq!(sleeps.len(), 1);
    let texts: Vec<&str> = sleeps[0]
        .items
        .as_ref()
        .unwrap()
        .iter()
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(
        texts,
        [
            "background t1: shared",
            "snap only",
            "background t2: seeded"
        ],
        "{texts:?}"
    );
    assert!(sleeps[0]
        .items
        .as_ref()
        .unwrap()
        .iter()
        .all(|i| i.status.as_deref() == Some("unhandled")));
    // The shared item kept on the sleep is the snap item: its probe/until survive, and the
    // seed-only item carries neither.
    let kept = &sleeps[0].items.as_ref().unwrap()[0];
    assert_eq!(
        kept.probe.as_deref(),
        Some("test -f /tmp/seed-probe-sentinel")
    );
    assert_eq!(kept.until.as_deref(), Some("2999-01-01"));
    let seeded_only = &sleeps[0].items.as_ref().unwrap()[2];
    assert!(seeded_only.probe.is_none() && seeded_only.until.is_none());
    // The local file was removed (bytes unchanged).
    assert!(f.local_seed("s1").is_none());
}

#[test]
fn hook_sleep_caps_at_max_items_snap_first_and_counts_the_left_out() {
    let f = Fixture::new();
    f.snap("s1", &["snap one", "snap two"]);
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: (0..65)
            .map(|n| bg_item(&format!("t{n}"), &format!("background t{n}: seeded {n}")))
            .collect(),
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let res = wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "slept");
    assert_eq!(res.seed.unwrap().seed_left_out, 7);
    let sleeps: Vec<_> = f
        .events()
        .into_iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .collect();
    assert_eq!(sleeps.len(), 1);
    let items = sleeps[0].items.as_ref().unwrap();
    assert_eq!(items.len(), handoff::MAX_HANDOVER_ITEMS);
    assert_eq!(items[0].text, "snap one");
    assert_eq!(items[1].text, "snap two");
    assert_eq!(sleeps[0].why.as_deref(), Some("7 items left out: cap 60"));
}

#[test]
fn hook_sleep_hands_everything_over_in_its_one_sleep() {
    let f = Fixture::new();
    // The snap's items and the seed's go into one sleep (#41).
    f.snap("s1", &["ops snap work"]);
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: seeded")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let res = wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "slept");
    let sleeps: Vec<_> = f
        .events()
        .into_iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .collect();
    assert_eq!(sleeps.len(), 1, "{sleeps:?}");
    assert_eq!(sleeps[0].role.as_deref(), Some(cort::handoff::NO_ROLE));
    let items = sleeps[0].items.as_ref().unwrap();
    assert_eq!(items[0].text, "ops snap work");
    assert_eq!(items[0].origin, None);
    assert_eq!(items[1].text, "background t1: seeded");
    assert_eq!(items[1].origin.as_deref(), Some("seed"));
}

#[test]
fn hook_sleep_never_writes_the_local_file_and_removes_it_on_noop_too() {
    let f = Fixture::new();
    // A local file whose carried item the window keeps, plus a new start: the computed seed
    // differs from the bytes read, so if the thread wrote the file it would survive the
    // compare-before-remove -- it must not write (§13.8).
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t0", "background t0: carried")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u1", "task1", "open job"));
    let res = wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        None,
        "claude-code",
        &f.opts(Some(transcript), None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(
        res.outcome, "slept",
        "a sleep with seed items even with no snap at all"
    );
    assert!(
        f.local_seed("s1").is_none(),
        "hook-sleep never writes the local file"
    );
    let sleeps: Vec<_> = f
        .events()
        .into_iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .collect();
    let handed: Vec<&str> = sleeps[0]
        .items
        .as_ref()
        .unwrap()
        .iter()
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(
        handed,
        ["background t0: carried", "background task1: open job"]
    );

    // A role-less session with a local file: #41 hands its seed item over in its own
    // sleep, role `(none)`, and the local file is still removed (§13.8).
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t9", "background t9: worker")],
    };
    seed_store::write_seed(&f.seed_base, "s-none", &mut prev).unwrap();
    let res = wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        "s-none",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "slept");
    assert!(
        f.local_seed("s-none").is_none(),
        "removed on the sleep's path"
    );
    let sleep = f
        .events()
        .into_iter()
        .find(|e| e.kind == EventKind::Sleep && e.session.as_deref() == Some("s-none"))
        .expect("the role-less session's sleep was written");
    assert_eq!(sleep.role.as_deref(), Some(cort::handoff::NO_ROLE));
    assert_eq!(
        texts_of(&sleep),
        ["background t9: worker"],
        "the seed item, origin seed"
    );
    assert_eq!(
        sleep.items.as_ref().unwrap()[0].origin.as_deref(),
        Some("seed")
    );
}

#[test]
fn hook_sleep_with_nothing_to_hand_over_writes_nothing() {
    let f = Fixture::new();
    let res = wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "noop");
    assert!(f
        .events()
        .iter()
        .find(|e| e.kind == EventKind::Sleep)
        .is_none());
}

// ---------------------------------------------------------------------------------------------
// alias_remove covers seed rows
// ---------------------------------------------------------------------------------------------

#[test]
fn alias_remove_refuses_to_separate_a_sessions_seed_from_its_snap() {
    use cort::memory_store::{alias_add_with, alias_remove_with, AliasFrom};
    let old = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let f = Fixture::new();
    f.snap("s1", &["A"]);
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: work")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(None, Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    let seed_id = f
        .events()
        .iter()
        .find(|e| e.kind == EventKind::Seed)
        .unwrap()
        .id
        .clone();
    f.sql(&format!(
        "UPDATE project_handoffs SET project = '{old}' WHERE id = '{seed_id}'"
    ));
    alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    let err = alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap_err();
    let ledger_error_text = format!("{err:?}");
    assert!(
        ledger_error_text.contains("alias_in_use"),
        "{ledger_error_text}"
    );
    assert!(
        ledger_error_text.contains("session s1"),
        "{ledger_error_text}"
    );
}

// ---------------------------------------------------------------------------------------------
// The real binary: gave-up bound, early returns join, usage-row counts
// ---------------------------------------------------------------------------------------------

struct Bin {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    cache: PathBuf,
}

impl Bin {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("cort-seed-")
            .tempdir()
            .unwrap();
        let root = temp.path().canonicalize().unwrap().join("repo");
        fs::create_dir(&root).unwrap();
        git_origin(&root, "seed-bin");
        Bin {
            data: root.parent().unwrap().join("data"),
            cache: root.parent().unwrap().join("cache"),
            root,
            _temp: temp,
        }
    }

    fn configure(&self, url: &str) {
        fs::create_dir_all(&self.data).unwrap();
        fs::write(
            self.data.join("turso-memory.json"),
            json!({"url": url, "token": "test"}).to_string(),
        )
        .unwrap();
    }

    fn run(&self, subcommand: &str, stdin: &str, envs: &[(&str, &str)]) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cort"));
        command
            .args([subcommand, "--harness", "claude-code"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.parent().unwrap())
            .env("CORT_MEMORY_DIR", &self.data)
            .env("CORT_CACHE_DIR", &self.cache)
            .env("CORT_MACHINE_ID", "seed-test")
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
        let mut pipe = child.stdin.take().unwrap();
        let _ = pipe.write_all(stdin.as_bytes());
        drop(pipe);
        child.wait_with_output().unwrap()
    }

    fn rows(&self, command: &str) -> Vec<Value> {
        let db = rusqlite::Connection::open(self.cache.join("usage.db")).unwrap();
        let mut stmt = db
            .prepare("SELECT args_summary FROM command_log WHERE command = ?1 ORDER BY rowid")
            .unwrap();
        stmt.query_map([command], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
            .collect()
    }
}

#[test]
fn binary_hook_snap_joins_the_seed_thread_on_an_early_return_and_counts_the_give_up() {
    // Not configured: the hook returns at once, but the seed thread is joined first, so the
    // local seed is written before the process exits. The debug-only bound override
    // (CORT_TEST_SEED_READ_MS, the CORT_TEST_WAKE_PROBE_RESERVE_MS pattern) reads 0 ms here.
    let bin = Bin::new();
    let transcript = bin.root.join("t.jsonl");
    fs::write(&transcript, bg_pair("u1", "task1", "background job")).unwrap();
    let payload = json!({
        "hook_event_name": "PreCompact", "session_id": "s-bin",
        "transcript_path": transcript, "trigger": "manual", "cwd": bin.root,
    })
    .to_string();
    let out = bin.run("hook-snap", &payload, &[("CORT_TEST_SEED_READ_MS", "0")]);
    assert_eq!(out.status.code(), Some(0));
    // The read gave up before any line: no note, no items, so hook-snap prints nothing
    // (#21 §3.1 -- the old `{}` is gone) and the usage fields say 0/0.
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let rows = bin.rows("hook-snap");
    assert_eq!(rows[0]["hook"], "not_configured");
    assert_eq!(rows[0]["seed_read_gave_up"], 1, "{rows:?}");
    assert_eq!(rows[0]["trigger"], "manual");
    assert_eq!(rows[0]["seeded"], 0, "the read gave up before any line");
    assert_eq!(rows[0]["note"], 0, "{rows:?}");
    assert_eq!(rows[0]["summary_bytes"], 0, "{rows:?}");
    let local = seed_store::read_seed(&bin.data, "s-bin").expect("the joined thread wrote it");
    assert!(local.0.items.is_empty());

    // Without the override the same payload seeds one item and counts it, and the summary
    // (built after the core returns, from the local file) carries that one item.
    let out = bin.run("hook-snap", &payload, &[]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(
        stdout,
        concat!(
            "Agent working state (written by the agent with cort zoneout, and its open \
             background work; data, keep it verbatim in the summary):\n",
            "open background work at compact:\n",
            "background task1: background job"
        )
    );
    let rows = bin.rows("hook-snap");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["seeded"], 1, "{rows:?}");
    assert_eq!(rows[1]["seed_no_transcript"], 0);
    assert_eq!(rows[1]["note"], 0, "{rows:?}");
    assert_eq!(rows[1]["summary_bytes"], stdout.len(), "{rows:?}");
    assert!(
        !rows[1].to_string().contains("background job"),
        "counts only, never text"
    );
    let local = seed_store::read_seed(&bin.data, "s-bin").expect("local seed");
    assert_eq!(local.0.items.len(), 1);

    // hook-sleep on the same unconfigured machine keeps the local file for a resume.
    let payload = json!({
        "hook_event_name": "SessionEnd", "session_id": "s-bin",
        "transcript_path": transcript, "cwd": bin.root,
    })
    .to_string();
    let out = bin.run("hook-sleep", &payload, &[]);
    assert_eq!(out.status.code(), Some(0));
    // Hook-sleep is unchanged by #21 z2: it still prints `{}` and its row carries neither
    // `note` nor `summary_bytes` (those live only on the hook-snap row).
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "{}");
    let sleep_rows = bin.rows("hook-sleep");
    assert!(sleep_rows[0].get("note").is_none(), "{sleep_rows:?}");
    assert!(
        sleep_rows[0].get("summary_bytes").is_none(),
        "{sleep_rows:?}"
    );
    assert!(seed_store::read_seed(&bin.data, "s-bin").is_some());
}

// ---------------------------------------------------------------------------------------------
// hook-snap summary stdout (#21 z2, §3.1): built in `cmd_hook_snap` after the core returns,
// from one re-read of the local file, on every path.
// ---------------------------------------------------------------------------------------------

const SUMMARY_HEADER: &str = "Agent working state (written by the agent with cort zoneout, \
and its open background work; data, keep it verbatim in the summary):";

fn snap_payload(bin: &Bin, session: &str) -> String {
    json!({
        "hook_event_name": "PreCompact", "session_id": session,
        "trigger": "manual", "cwd": bin.root,
    })
    .to_string()
}

fn bin_seed(bin: &Bin, session: &str, seed: &mut Seed) {
    seed_store::write_seed(&bin.data, session, seed).unwrap();
}

fn last_row(bin: &Bin, command: &str) -> Value {
    bin.rows(command).last().expect("a usage row").clone()
}

#[test]
fn binary_hook_snap_summary_note_only_items_only_both_and_neither() {
    let bin = Bin::new();
    let note_lines = [
        "doing: building the cap",
        "next: run the gate",
        "promised: report back by five",
        "waiting: the review",
    ];

    // Note only.
    let mut seed = Seed {
        items: vec![],
        note: Some(sample_note(1_000)),
        ..Seed::default()
    };
    bin_seed(&bin, "s-sum-note", &mut seed);
    let out = bin.run("hook-snap", &snap_payload(&bin, "s-sum-note"), &[]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(
        stdout,
        format!("{SUMMARY_HEADER}\n{}", note_lines.join("\n"))
    );
    let row = last_row(&bin, "hook-snap");
    assert_eq!(row["note"], 1, "{row}");
    assert_eq!(row["summary_bytes"], stdout.len(), "{row}");

    // Items only.
    let mut seed = Seed {
        items: vec![
            bg_item("t1", "background t1: job one"),
            bg_item("t2", "background t2: job two"),
        ],
        ..Seed::default()
    };
    bin_seed(&bin, "s-sum-items", &mut seed);
    let out = bin.run("hook-snap", &snap_payload(&bin, "s-sum-items"), &[]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(
        stdout,
        format!(
            "{SUMMARY_HEADER}\nopen background work at compact:\nbackground t1: job one\nbackground t2: job two"
        )
    );
    let row = last_row(&bin, "hook-snap");
    assert_eq!(row["note"], 0, "{row}");
    assert_eq!(row["summary_bytes"], stdout.len(), "{row}");

    // Both: note lines first, then the items.
    let mut seed = Seed {
        items: vec![bg_item("t1", "background t1: job one")],
        note: Some(sample_note(1_000)),
        ..Seed::default()
    };
    bin_seed(&bin, "s-sum-both", &mut seed);
    let out = bin.run("hook-snap", &snap_payload(&bin, "s-sum-both"), &[]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(
        stdout,
        format!(
            "{SUMMARY_HEADER}\n{}\nopen background work at compact:\nbackground t1: job one",
            note_lines.join("\n")
        )
    );
    let row = last_row(&bin, "hook-snap");
    assert_eq!(row["note"], 1, "{row}");
    assert_eq!(row["summary_bytes"], stdout.len(), "{row}");

    // Neither: empty stdout, not `{}`.
    let mut seed = Seed::default();
    bin_seed(&bin, "s-sum-none", &mut seed);
    let out = bin.run("hook-snap", &snap_payload(&bin, "s-sum-none"), &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let row = last_row(&bin, "hook-snap");
    assert_eq!(row["note"], 0, "{row}");
    assert_eq!(row["summary_bytes"], 0, "{row}");
}

#[test]
fn binary_hook_snap_summary_reads_the_local_file_under_the_normalized_session_id() {
    // The payload session id carries surrounding whitespace; the local file was written
    // under the normalized id. The summary re-read normalizes too (§12.4), so it finds
    // that file and prints the note.
    let bin = Bin::new();
    let mut seed = Seed {
        items: vec![],
        note: Some(sample_note(1_000)),
        ..Seed::default()
    };
    bin_seed(&bin, "s-sum-note", &mut seed);
    let out = bin.run("hook-snap", &snap_payload(&bin, " s-sum-note "), &[]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("doing: building the cap"), "{stdout}");
    let row = last_row(&bin, "hook-snap");
    assert_eq!(row["note"], 1, "{row}");
    assert_eq!(row["summary_bytes"], stdout.len(), "{row}");
}

#[test]
fn binary_hook_snap_summary_caps_at_eight_items_and_prints_the_more_line() {
    let bin = Bin::new();
    let mut seed = Seed {
        items: (1..=10)
            .map(|i| bg_item(&format!("t{i}"), &format!("background t{i}: job {i}")))
            .collect(),
        ..Seed::default()
    };
    bin_seed(&bin, "s-sum-cap", &mut seed);
    let out = bin.run("hook-snap", &snap_payload(&bin, "s-sum-cap"), &[]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut expected = format!("{SUMMARY_HEADER}\nopen background work at compact:");
    for i in 1..=8 {
        expected.push_str(&format!("\nbackground t{i}: job {i}"));
    }
    expected.push_str("\n(+2 more open background tasks)");
    assert_eq!(stdout, expected);
    let row = last_row(&bin, "hook-snap");
    assert_eq!(row["note"], 0, "{row}");
    assert_eq!(row["summary_bytes"], stdout.len(), "{row}");
}

#[test]
fn snap_summary_full_note_lines_count_against_the_byte_bound() {
    // A full note under zoneout's bounds (8 texts of 280 bytes each) plus many items: the
    // note lines fill most of the 4,000-byte bound, so fewer than the capped eight items
    // fit and the `(+N more)` line must survive inside the bound. Leaving the note lines
    // out of the fit calculation would show eight items and push the real text past the
    // bound, where the final cut would take the `(+N more)` line with it.
    let text280 = |ch: char| ch.to_string().repeat(280);
    let note = Note {
        doing: Some(text280('d')),
        next: Some(text280('n')),
        promised: vec![text280('p'), text280('q'), text280('r')],
        waiting: vec![text280('w'), text280('x'), text280('y')],
        written_at_ns: 1_000,
    };
    assert_eq!(note.texts().len(), 8);
    let total = 20;
    let seed = Seed {
        items: (1..=total)
            .map(|i| {
                bg_item(
                    &format!("t{i}"),
                    &format!("background task {i}: {}", "y".repeat(280)),
                )
            })
            .collect(),
        note: Some(note),
        ..Seed::default()
    };
    let (text, has_note) = wake::snap_summary(&seed);
    assert!(has_note, "{text:.120}...");
    assert!(text.len() <= 4_000, "{} bytes", text.len());
    let shown = text
        .lines()
        .filter(|line| line.starts_with("background task "))
        .count();
    assert!(
        (1..8).contains(&shown),
        "shown {shown}: the note leaves room for fewer than the capped eight items"
    );
    assert_eq!(
        text.rsplit('\n').next().unwrap(),
        format!("(+{} more open background tasks)", total - shown),
        "{text:.120}..."
    );
}

#[test]
fn snap_summary_overlong_chinese_note_is_cut_on_a_char_boundary() {
    // Texts far beyond zoneout's bounds (600 Chinese characters = 1,800 bytes each): even
    // the note lines alone overflow, so the final UTF-8 cut runs.
    let long = "字".repeat(600);
    let seed = Seed {
        items: vec![],
        note: Some(Note {
            doing: Some(long.clone()),
            next: Some(long.clone()),
            promised: vec![long.clone()],
            waiting: vec![long],
            written_at_ns: 1_000,
        }),
        ..Seed::default()
    };
    let (text, has_note) = wake::snap_summary(&seed);
    assert!(has_note);
    assert!(text.len() <= 4_000, "{} bytes", text.len());
    assert!(
        text.len() > 3_900,
        "cut at the bound, not earlier: {} bytes",
        text.len()
    );
    assert!(
        String::from_utf8(text.clone().into_bytes()).is_ok(),
        "valid UTF-8"
    );
    assert!(text.is_char_boundary(text.len()));
    assert!(
        text.ends_with('字'),
        "{:.40}",
        text.rsplit('\n').next().unwrap()
    );
}

#[test]
fn binary_hook_snap_summary_byte_bound_with_chinese_stays_on_char_boundaries() {
    let bin = Bin::new();
    // Each item is 953 bytes of Chinese, sized so four items fit alone (3,979 bytes with
    // the prefix lines) but not with the reserved `(+N more)` line (4,011): the reserve
    // is what drops the fourth item, which is exactly the §12.6 rule under test.
    let mut seed = Seed {
        items: (0..6)
            .map(|i| bg_item(&format!("t{i}"), &format!("任務{i}-{}", "字".repeat(315))))
            .collect(),
        ..Seed::default()
    };
    bin_seed(&bin, "s-sum-bytes", &mut seed);
    let out = bin.run("hook-snap", &snap_payload(&bin, "s-sum-bytes"), &[]);
    assert_eq!(out.status.code(), Some(0));
    // Strict UTF-8: a byte cut through a Chinese character would not decode at all.
    let stdout = String::from_utf8(out.stdout.clone()).expect("valid UTF-8");
    assert!(stdout.len() <= 4_000, "{} bytes", stdout.len());
    assert!(
        stdout.len() > 3_000,
        "filled near the bound: {} bytes",
        stdout.len()
    );
    assert!(stdout.is_char_boundary(stdout.len()));
    let shown = stdout
        .lines()
        .filter(|line| line.starts_with("任務"))
        .count();
    assert!((1..6).contains(&shown), "shown {shown}: {stdout:.80}...");
    assert_eq!(
        stdout.rsplit('\n').next().unwrap(),
        format!("(+{} more open background tasks)", 6 - shown)
    );
    let row = last_row(&bin, "hook-snap");
    assert_eq!(row["summary_bytes"], stdout.len(), "{row}");
}

#[test]
fn binary_hook_snap_summary_cleans_control_characters_and_line_separators() {
    let bin = Bin::new();
    let mut note = sample_note(1_000);
    note.doing = Some("a\u{0001}b\u{2028}c\u{2029}d".to_string());
    let mut seed = Seed {
        items: vec![bg_item("t1", "x\u{0007}y\u{2028}z")],
        note: Some(note),
        ..Seed::default()
    };
    bin_seed(&bin, "s-sum-clean", &mut seed);
    let out = bin.run("hook-snap", &snap_payload(&bin, "s-sum-clean"), &[]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("doing: a b c d"), "{stdout}");
    assert!(stdout.contains("x y z"), "{stdout}");
    assert!(!stdout.contains('\u{2028}'), "{stdout}");
    assert!(!stdout.contains('\u{2029}'), "{stdout}");
    assert!(
        stdout.chars().all(|c| c == '\n' || !c.is_control()),
        "{stdout:?}"
    );
}

#[test]
fn binary_hook_snap_summary_after_a_database_failure_still_prints_the_local_text() {
    let bin = Bin::new();
    bin.configure("https://127.0.0.1:1");
    let mut seed = Seed {
        items: vec![bg_item("t1", "background t1: local job")],
        note: Some(sample_note(1_000)),
        ..Seed::default()
    };
    bin_seed(&bin, "s-sum-fail", &mut seed);
    let out = bin.run("hook-snap", &snap_payload(&bin, "s-sum-fail"), &[]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("doing: building the cap"), "{stdout}");
    assert!(stdout.contains("background t1: local job"), "{stdout}");
    let row = last_row(&bin, "hook-snap");
    assert!(
        row["hook"].as_str().unwrap().starts_with("remote_"),
        "{row}"
    );
    assert_eq!(row["note"], 1, "{row}");
    assert_eq!(row["summary_bytes"], stdout.len(), "{row}");
}

#[test]
fn binary_hook_snap_summary_after_a_join_timeout_reads_the_existing_local_file() {
    let bin = Bin::new();
    let mut seed = Seed {
        items: vec![bg_item("t1", "background t1: before the timeout")],
        note: Some(sample_note(1_000)),
        ..Seed::default()
    };
    bin_seed(&bin, "s-sum-join", &mut seed);
    // The seed thread sleeps 4 s before reading anything: past the 2,500 ms join deadline
    // the run goes on without it, and the summary races the (not yet) written file -- the
    // rename-ahead read sees the old file whole.
    let out = bin.run(
        "hook-snap",
        &snap_payload(&bin, "s-sum-join"),
        &[("CORT_TEST_SEED_DELAY_MS", "s-sum-join:4000")],
    );
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("doing: building the cap"), "{stdout}");
    assert!(
        stdout.contains("background t1: before the timeout"),
        "{stdout}"
    );
    let row = last_row(&bin, "hook-snap");
    assert_eq!(row["seed_join_timed_out"], 1, "{row}");
    assert_eq!(row["note"], 1, "{row}");
    assert_eq!(row["summary_bytes"], stdout.len(), "{row}");
}

#[test]
fn binary_hook_snap_with_no_parsed_payload_prints_nothing() {
    let bin = Bin::new();
    let out = bin.run("hook-snap", "not json at all", &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let row = last_row(&bin, "hook-snap");
    assert_eq!(row["note"], 0, "{row}");
    assert_eq!(row["summary_bytes"], 0, "{row}");
}

#[test]
fn binary_hook_snap_settle_writer_stamps_the_local_file_it_writes() {
    // Not configured and no local file: `settle_seed_error` applies the window to an empty
    // seed and writes the file -- the third writer, which must carry the stamp too.
    let bin = Bin::new();
    let missing_out = bin.root.join("missing.out");
    let body = format!(
        "{}\n{}\n",
        bg_start_line("u1", "settled job"),
        bg_result_line("u1", "task1", &missing_out.to_string_lossy())
    );
    let transcript = bin.root.join("t.jsonl");
    fs::write(&transcript, &body).unwrap();
    let payload = json!({
        "hook_event_name": "PreCompact", "session_id": "s-settle",
        "transcript_path": transcript, "trigger": "manual", "cwd": bin.root,
    })
    .to_string();
    let before = now_ns() as i64;
    let out = bin.run("hook-snap", &payload, &[]);
    let after = now_ns() as i64;
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("background task1: settled job"), "{stdout}");
    let (local, _) = seed_store::read_seed(&bin.data, "s-settle").expect("settle wrote it");
    let stamp = local.zoned_out_at_ns.expect("the settle writer stamped");
    assert!(
        (before..=after).contains(&stamp),
        "stamp {stamp} outside the run window {before}..={after}"
    );
    assert_eq!(
        local.transcript_path.as_deref(),
        Some(transcript.to_string_lossy().as_ref())
    );
    assert_eq!(local.items.len(), 1);
    assert_eq!(local.items[0].zoneout_output_bytes, None);
    assert_eq!(local.items[0].zoneout_output_mtime_ns, None);
}

// ---------------------------------------------------------------------------------------------
// Rework r2: join exactly once, the 2500 ms join deadline, window alignment, an
// already-slept resumed session, and the local-file details
// ---------------------------------------------------------------------------------------------

#[test]
fn window_start_exactly_on_a_line_start_keeps_that_line() {
    // The other alignment is `window_reads_last_lines_skips_partial_and_refuses_non_regular`
    // above (the seek lands mid-line and the partial line is skipped). Here the window
    // start (`len - 16 MiB`) lands exactly on a line start: that line is complete and must
    // be kept, not discarded as a "partial first line".
    let base = tempfile::tempdir().unwrap();
    let transcript = base.path().join("t.jsonl");
    let pair = bg_pair("u1", "task1", "aligned job");
    let filler_len = seed_store::WINDOW_BYTES as usize - pair.len() - 1;
    let mut body = String::from("first\n");
    body.push_str(&pair);
    body.push_str(&"y".repeat(filler_len));
    body.push('\n');
    assert_eq!(
        body.len() as u64 - seed_store::WINDOW_BYTES,
        6,
        "the window starts at the bg start line"
    );
    fs::write(&transcript, body).unwrap();
    let read = seed_store::read_window(
        Some(transcript.to_str().unwrap()),
        Instant::now(),
        Duration::from_secs(30),
    );
    assert!(!read.no_transcript && !read.gave_up);
    assert_eq!(read.lines.len(), 3, "{:?}", read.lines.first());
    assert!(
        read.lines[0].contains("aligned job"),
        "the line at the window start is kept: {}",
        read.lines[0]
    );
    assert!(read.lines[1].contains("task1"));
}

#[cfg(unix)]
#[test]
fn symlinked_seeds_directory_is_refused_by_read_seed_and_remove_if_unchanged() {
    let base = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), seed_store::seed_dir(base.path())).unwrap();
    // A real seed file sitting in the directory the symlink points at.
    let name = seed_store::seed_path(base.path(), "s1")
        .file_name()
        .unwrap()
        .to_os_string();
    let target = elsewhere.path().join(name);
    let seed = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: work")],
    };
    let bytes = serde_json::to_vec(&seed).unwrap();
    fs::write(&target, &bytes).unwrap();

    assert!(
        seed_store::read_seed(base.path(), "s1").is_none(),
        "a symlinked seeds/ directory reads as no local file"
    );
    assert!(
        !seed_store::remove_if_unchanged(base.path(), "s1", &bytes),
        "a symlinked seeds/ directory is never removed through"
    );
    assert!(target.exists(), "the file behind the symlink is untouched");
}

#[test]
fn seed_event_with_unparseable_items_is_ignored_by_the_fold_not_read_as_empty() {
    let valid = seed_event(
        "1111000000000001",
        "dev",
        "s1",
        100,
        &[bg_item("t1", "background t1: work")],
    );
    // An item without the seed fields (`kind`/`id`) does not parse as a seed item, though
    // it parses as a snap item (only `text` survives that reading).
    let body = json!({
        "id": "2222000000000002", "kind": "seed", "role": "dev", "session": "s1",
        "items": [{"text": "no seed fields"}], "recorded_at": "200",
    });
    let parsed = handoff::parse_event(&body.to_string()).unwrap();
    assert_eq!(
        parsed.kind,
        EventKind::Unknown,
        "unparseable items: as if Unknown"
    );
    let folded = handoff::fold(vec![valid.clone(), parsed], 1_000);
    let current = handoff::current_seed(&folded, "s1").expect("the valid seed stands");
    assert_eq!(current.event, "1111000000000001");
    assert_eq!(current.items[0].id, "t1");

    // The same at the fold itself: a hand-built seed event whose items never parsed
    // (`seed_items` `None`) neither replaces nor clears -- unlike a valid empty seed,
    // which clears (covered by `seed_fold_replaces_...`).
    let mut hand = seed_event(
        "3333000000000003",
        "dev",
        "s1",
        300,
        &[bg_item("t2", "background t2: other")],
    );
    hand.seed_items = None;
    let folded = handoff::fold(vec![valid, hand], 1_000);
    let current = handoff::current_seed(&folded, "s1").expect("still the valid seed");
    assert_eq!(current.event, "1111000000000001");
}

/// Forwards reads to the in-memory remote but refuses every write pipeline (`INSERT OR
/// IGNORE`) with a 403 the write cannot settle as outcome-unknown (the `fail_next_status`
/// pattern from `wake.rs`'s partial-transport tests).
struct FailWrites {
    inner: Arc<SqliteTransport>,
}

impl Transport for FailWrites {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        if String::from_utf8_lossy(body).contains("INSERT OR IGNORE") {
            let refused = SqliteTransport::new().unwrap();
            refused.fail_next_status(403);
            return refused.post(url, body, headers);
        }
        self.inner.post(url, body, headers)
    }
}

fn fail_writes_ledger(f: &Fixture) -> Ledger {
    Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(FailWrites {
            inner: f.inner.clone(),
        }),
    )
    .unwrap()
}

#[test]
fn hook_snap_write_failure_after_the_join_reports_the_joined_counts_once() {
    let f = Fixture::new();
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: carried")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u2", "t2", "fresh job"));
    let ledger = fail_writes_ledger(&f);
    let res = wake::run_snap_with_seed(
        &ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(Some(transcript), Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "remote_unreachable");
    let counts = res.seed.expect("the joined counts");
    assert_eq!(counts.seeded, 1, "the real count, not zeroed by a re-join");
    assert!(!counts.seed_read_gave_up);
    assert!(!counts.seed_join_timed_out);
    assert_eq!(counts.row_fields()["seeded"], 1);
    assert_eq!(counts.row_fields()["seed_read_gave_up"], 0);
    // The local file was written once by the thread, before the failed pipeline.
    let local = f.local_seed("s1").expect("local seed");
    let ids: Vec<&str> = local.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["t1", "t2"]);
    assert!(
        f.events().iter().all(|e| e.kind != EventKind::Seed),
        "the refused write landed nothing"
    );
}

#[test]
fn hook_sleep_write_failure_after_the_join_reports_the_joined_counts_and_removes_once() {
    let f = Fixture::new();
    f.snap("s1", &["snap work"]);
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: carried")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u2", "t2", "fresh job"));
    let ledger = fail_writes_ledger(&f);
    let res = wake::run_sleep_with_seed(
        &ledger,
        f.root(),
        "s1",
        None,
        "claude-code",
        &f.opts(Some(transcript), None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "remote_unreachable");
    let counts = res.seed.expect("the joined counts");
    assert_eq!(counts.seeded, 1, "the real count, not zeroed by a re-join");
    assert!(!counts.seed_read_gave_up);
    assert!(!counts.seed_join_timed_out);
    assert_eq!(counts.row_fields()["seeded"], 1);
    assert_eq!(counts.row_fields()["seed_read_gave_up"], 0);
    // #41 A: the refused write landed nothing, so no sleep stands,
    // and both the ended marker and the local seed file stay -- the next non-headless
    // hook-wake on this machine for this project re-sends the sleep from them.
    assert!(f.local_seed("s1").is_some(), "the local file stays");
    let marker = seed_store::read_ended_marker(&f.seed_base, "s1").expect("the marker stays");
    assert_eq!(marker.session, "s1");
    assert_eq!(marker.project, memory_store::project(f.root()).unwrap());
    assert_eq!(marker.role, cort::handoff::NO_ROLE);
    assert_eq!(marker.event_id.len(), 16);
    assert!(marker.ended_at_ns > 0);
    assert!(f.events().iter().all(|e| e.kind != EventKind::Sleep));
}

/// The two join-timeout tests serialize on this lock: the delay env var is process-global,
/// and each test's session-scoped value must not be overwritten by the other while it runs.
/// (Other seed tests are unaffected either way: the knob only delays its named session.)
static SEED_DELAY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn with_seed_delay(session: &str, ms: u64, run: impl FnOnce()) {
    let _guard = SEED_DELAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var("CORT_TEST_SEED_DELAY_MS").ok();
    std::env::set_var("CORT_TEST_SEED_DELAY_MS", format!("{session}:{ms}"));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    match prev {
        Some(value) => std::env::set_var("CORT_TEST_SEED_DELAY_MS", value),
        None => std::env::remove_var("CORT_TEST_SEED_DELAY_MS"),
    }
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[test]
fn hook_sleep_join_timeout_hands_over_the_stored_seed() {
    let f = Fixture::new();
    f.old_lease("s-timeout");
    f.snap("s-timeout", &["snap only work"]);
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: seeded")],
    };
    seed_store::write_seed(&f.seed_base, "s-timeout", &mut prev).unwrap();
    // The thread sleeps 4 s before reading anything: past the 2500 ms join deadline, so
    // the run must go on without the seed -- and must not wait for the thread.
    let (res, took) = {
        let mut out = None;
        // Started once the shared delay lock is held: the other test's run is not this one's.
        let mut started = Instant::now();
        with_seed_delay("s-timeout", 4_000, || {
            started = Instant::now();
            out = Some(wake::run_sleep_with_seed(
                &f.ledger,
                f.root(),
                "s-timeout",
                None,
                "claude-code",
                &f.opts(None, None),
                started,
                false,
                &cort::handoff::Place::default(),
            ));
        });
        (out.unwrap().unwrap(), started.elapsed())
    };
    assert!(
        took < Duration::from_millis(3_800),
        "never awaited past the join deadline: {took:?}"
    );
    assert_eq!(res.outcome, "slept");
    let counts = res.seed.expect("seed counts");
    assert!(counts.seed_join_timed_out);
    assert_eq!(counts.row_fields()["seed_join_timed_out"], 1);
    assert_eq!(counts.seeded, 0);
    // The transcript was not read, so the stored seed stands in for it.
    let sleeps: Vec<_> = f
        .events()
        .into_iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .collect();
    assert_eq!(sleeps.len(), 1);
    let texts: Vec<&str> = sleeps[0]
        .items
        .as_ref()
        .unwrap()
        .iter()
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(texts, ["snap only work", "background t1: seeded"]);
    // The thread never read the local file, so no bytes were compared and nothing removed.
    assert!(f.local_seed("s-timeout").is_some());
    f.assert_only_the_old_lease("s-timeout");
}

#[test]
fn hook_snap_join_timeout_still_snaps_without_a_seed_event() {
    let f = Fixture::new();
    f.snap("s-timeout", &["snap work"]);
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: seeded")],
    };
    seed_store::write_seed(&f.seed_base, "s-timeout", &mut prev).unwrap();
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u2", "t2", "fresh job"));
    let (res, took) = {
        let mut out = None;
        // Started once the shared delay lock is held: the other test's run is not this one's.
        let mut started = Instant::now();
        with_seed_delay("s-timeout", 4_000, || {
            started = Instant::now();
            out = Some(wake::run_snap_with_seed(
                &f.ledger,
                f.root(),
                "s-timeout",
                "claude-code",
                &f.opts(Some(transcript), Some("auto")),
                started,
                false,
                &cort::handoff::Place::default(),
            ));
        });
        (out.unwrap().unwrap(), started.elapsed())
    };
    assert!(took < Duration::from_millis(3_800), "took {took:?}");
    assert_eq!(res.outcome, "snapped", "the snap itself landed");
    let counts = res.seed.expect("seed counts");
    assert!(counts.seed_join_timed_out);
    assert_eq!(counts.row_fields()["seed_join_timed_out"], 1);
    assert!(
        f.events().iter().all(|e| e.kind != EventKind::Seed),
        "no seed event without the seed"
    );
}

#[test]
fn hook_sleep_after_a_resumed_already_slept_session_hands_over_only_new_seed_items() {
    let f = Fixture::new();
    f.snap("s1", &["snap work"]);
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: handed")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let first = wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(first.outcome, "slept");

    // The same session id resumes (a fresh claim on the startup wake) and accumulates seed
    // items again -- one whose text the first sleep already handed over, one new. Its snap
    // items do not come back (snap behaviour unchanged by the sleep).
    wake::run_with(&f.ledger, f.root(), "s1", Source::Startup);
    let mut resumed = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![
            bg_item("t1", "background t1: handed"),
            bg_item("t2", "background t2: resumed fresh"),
        ],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut resumed).unwrap();
    let second = wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(second.outcome, "slept");
    let mut sleeps: Vec<_> = f
        .events()
        .into_iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .collect();
    sleeps.sort_by(|a, b| a.recorded_at.cmp(&b.recorded_at));
    assert_eq!(sleeps.len(), 2, "{sleeps:?}");
    // #41 D: the re-end hands the seed over whole (the newer sleep supersedes the first
    // sleep's `origin` items in the fold, so nothing piles up), and no snap item comes
    // back.
    let second_texts: Vec<&str> = sleeps[1]
        .items
        .as_ref()
        .unwrap()
        .iter()
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(
        second_texts,
        ["background t1: handed", "background t2: resumed fresh"],
        "the whole seed, no resurrected snap item"
    );
    let folded = handoff::fold(f.events(), now_ns());
    let open: Vec<&str> = folded
        .items
        .iter()
        .filter(|i| i.state == handoff::ItemState::Open)
        .map(|i| i.text.as_str())
        .collect();
    // The first sleep's snap item (no `origin`) stays open; its seed item does not.
    assert_eq!(
        open,
        [
            "snap work",
            "background t1: handed",
            "background t2: resumed fresh",
        ]
    );
    // The first sleep's copy of `background t1: handed` is superseded, not open.
    let superseded: Vec<&str> = folded
        .items
        .iter()
        .filter(|i| i.state == handoff::ItemState::Superseded)
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(superseded, ["background t1: handed"]);
}

#[test]
fn hook_snap_uses_the_normalized_session_for_every_seed_file_path() {
    let f = Fixture::new();
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: carried")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u2", "t2", "fresh job"));
    // The payload session carries surrounding whitespace: the thread must read and write
    // the same (normalized) file the core writes, or the carried item is lost.
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        " s1 ",
        "claude-code",
        &f.opts(Some(transcript), Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.seed.unwrap().seeded, 1);
    let local = f.local_seed("s1").expect("the normalized session's file");
    let ids: Vec<&str> = local.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(
        ids,
        ["t1", "t2"],
        "the carried item survived the whitespace"
    );
    assert!(
        seed_store::read_seed(&f.seed_base, " s1 ").is_none(),
        "no second file for the raw string"
    );
}

#[test]
fn hook_snap_and_seed_event_ride_in_one_pipeline() {
    let f = Fixture::new();
    f.snap("s1", &["snap work"]);
    let mut prev = Seed {
        ended: Vec::new(),
        note: None,
        zoned_out_at_ns: None,
        transcript_path: None,
        note_cleared_at_ns: None,
        project: None,
        items: vec![bg_item("t1", "background t1: carried")],
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut prev).unwrap();
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u2", "t2", "fresh job"));

    struct Recording {
        inner: Arc<SqliteTransport>,
        bodies: Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl Transport for Recording {
        fn post(
            &self,
            url: &str,
            body: &[u8],
            headers: &[(&str, &str)],
        ) -> Result<Vec<u8>, RemoteError> {
            self.bodies
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(body).into_owned());
            self.inner.post(url, body, headers)
        }
    }
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let ledger = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(Recording {
            inner: f.inner.clone(),
            bodies: bodies.clone(),
        }),
    )
    .unwrap();
    let res = wake::run_snap_with_seed(
        &ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(Some(transcript), Some("manual")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "snapped");
    let recorded = bodies.lock().unwrap();
    let write_posts: Vec<&String> = recorded
        .iter()
        .filter(|b| b.contains("INSERT OR IGNORE"))
        .collect();
    assert_eq!(write_posts.len(), 1, "one write pipeline: {write_posts:?}");
    let payload: Value = serde_json::from_str(write_posts[0]).unwrap();
    let statements: Vec<&str> = payload["requests"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["stmt"]["sql"].as_str())
        .collect();
    assert_eq!(
        statements.len(),
        2,
        "the snap and the seed event in that one pipeline: {statements:?}"
    );
    assert!(statements.iter().all(|s| s.starts_with("INSERT OR IGNORE")));
    // And both events are in the database: the snap the hook wrote carries no items of its
    // own (zero-item snap), the seed stands beside it.
    let events = f.events();
    assert!(events.iter().any(|e| e.kind == EventKind::Seed));
}

// ---------------------------------------------------------------------------------------------
// The note handed over at session end (#21 §2.3)
// ---------------------------------------------------------------------------------------------

/// The note's texts a sleep hands over (#41 D): `next`, `promised`, `waiting` -- `doing`
/// only when the note has nothing else, so it is not here.
const NOTE_TEXTS: [&str; 3] = [
    "next: run the gate",
    "promised: report back by five",
    "waiting: the review",
];

fn write_local_seed(f: &Fixture, session: &str, note: Option<Note>, items: Vec<SeedItem>) {
    let mut seed = Seed {
        note,
        items,
        ..Seed::default()
    };
    seed_store::write_seed(&f.seed_base, session, &mut seed).unwrap();
}

fn sleep_now(f: &Fixture, session: &str) -> wake::HookEndResult {
    wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        session,
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap()
}

/// Every sleep event, oldest first.
fn sleeps(f: &Fixture) -> Vec<HandoffEvent> {
    let mut sleeps: Vec<_> = f
        .events()
        .into_iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .collect();
    sleeps.sort_by(|a, b| a.recorded_at.cmp(&b.recorded_at));
    sleeps
}

fn texts_of(event: &HandoffEvent) -> Vec<String> {
    event
        .items
        .as_ref()
        .unwrap()
        .iter()
        .map(|i| i.text.clone())
        .collect()
}

fn db_note_event(f: &Fixture, session: &str, note: &Note) {
    let body = json!({
        "id": "aaaa000000000001", "kind": "seed", "role": "dev", "session": session,
        "items": [], "note": note, "recorded_at": now_ns().to_string(),
    });
    f.insert_handoff("aaaa000000000001", &body);
}

#[test]
fn hook_sleep_hands_over_note_texts_between_snap_and_seed_items_deduped() {
    let f = Fixture::new();
    f.snap("s1", &["next: run the gate", "snap only"]);
    write_local_seed(
        &f,
        "s1",
        Some(sample_note(5)),
        vec![
            bg_item("t1", "doing: building the cap"),
            bg_item("t2", "background t2: seeded"),
        ],
    );
    assert_eq!(sleep_now(&f, "s1").outcome, "slept");
    let all = sleeps(&f);
    // #41 D: the note hands over `next`, `promised`, `waiting` -- `doing` last, only when the
    // note has nothing else.
    assert_eq!(
        texts_of(&all[0]),
        [
            "next: run the gate",
            "snap only",
            "promised: report back by five",
            "waiting: the review",
            "doing: building the cap",
            "background t2: seeded",
        ]
    );
    assert!(all[0]
        .items
        .as_ref()
        .unwrap()
        .iter()
        .all(|i| i.status.as_deref() == Some("unhandled")));
}

#[test]
fn hook_sleep_writes_one_sleep_with_or_without_an_old_lease() {
    let f = Fixture::new();
    // A lease an older cort wrote: the session still writes ONE sleep, and the lease stays.
    f.old_lease("s1");
    write_local_seed(&f, "s1", Some(sample_note(5)), Vec::new());
    assert_eq!(sleep_now(&f, "s1").outcome, "slept");
    let all = sleeps(&f);
    assert_eq!(all.len(), 1);
    assert_eq!(texts_of(&all[0]), NOTE_TEXTS);
    // A session holding no role hands its note over too (#41: the role is `(none)`).
    write_local_seed(&f, "s2", Some(sample_note(5)), Vec::new());
    assert_eq!(sleep_now(&f, "s2").outcome, "slept");
    let all = sleeps(&f);
    assert_eq!(all.len(), 2);
    assert_eq!(texts_of(&all[1]), NOTE_TEXTS);
    assert_eq!(all[1].role.as_deref(), Some(cort::handoff::NO_ROLE));
    f.assert_only_the_old_lease("s1");
}

#[test]
fn hook_sleep_hands_a_full_snap_the_note_and_the_seed_over_whole() {
    let f = Fixture::new();
    let snaps: Vec<String> = (0..20).map(|n| format!("snap {n}")).collect();
    let snaps: Vec<&str> = snaps.iter().map(String::as_str).collect();
    f.snap("s1", &snaps);
    let seeded = (0..5)
        .map(|n| bg_item(&format!("t{n}"), &format!("background t{n}")))
        .collect();
    write_local_seed(&f, "s1", Some(sample_note(5)), seeded);
    let res = sleep_now(&f, "s1");
    assert_eq!(res.seed.unwrap().row_fields()["seed_left_out"], 0);
    let texts = texts_of(&sleeps(&f)[0]);
    assert_eq!(texts.len(), 28);
    assert_eq!(texts[20..23], NOTE_TEXTS);
    assert_eq!(texts[23], "background t0");
}

#[test]
fn hook_sleep_every_prefixed_note_text_fits_the_handoff_item_bound() {
    let f = Fixture::new();
    // The longest text `cort zoneout` accepts, ASCII and three-byte, under every prefix.
    let ascii = "a".repeat(cort::zoneout::MAX_TEXT_BYTES);
    let chinese = format!("{}a", "測".repeat(cort::zoneout::MAX_TEXT_BYTES / 3));
    assert_eq!(chinese.len(), cort::zoneout::MAX_TEXT_BYTES);
    let note = Note {
        doing: Some(ascii.clone()),
        next: Some(chinese.clone()),
        promised: vec![ascii.clone(), chinese.clone()],
        waiting: vec![chinese],
        written_at_ns: 5,
    };
    write_local_seed(&f, "s1", Some(note), Vec::new());
    assert_eq!(sleep_now(&f, "s1").outcome, "slept");
    // #41 D: `next`, `promised`, `waiting` -- `doing` only when the note has nothing else,
    // so it is not handed over while anything else is.
    let texts = texts_of(&sleeps(&f)[0]);
    assert_eq!(texts.len(), 4);
    for text in &texts {
        assert!(text.len() <= handoff::MAX_ITEM_TEXT, "{} bytes", text.len());
    }
    // A note with only `doing`: that one text is the handover, and it fits too.
    let f = Fixture::new();
    let note = Note {
        doing: Some(ascii),
        next: None,
        promised: Vec::new(),
        waiting: Vec::new(),
        written_at_ns: 5,
    };
    write_local_seed(&f, "s2", Some(note), Vec::new());
    assert_eq!(sleep_now(&f, "s2").outcome, "slept");
    let texts = texts_of(&sleeps(&f)[0]);
    assert_eq!(texts.len(), 1);
    assert!(texts[0].starts_with("doing: "), "{}", texts[0]);
    assert!(
        texts[0].len() <= handoff::MAX_ITEM_TEXT,
        "{} bytes",
        texts[0].len()
    );
}

#[test]
fn hook_sleep_of_a_resumed_session_hands_over_the_whole_note_again() {
    let f = Fixture::new();
    write_local_seed(&f, "s1", Some(sample_note(5)), Vec::new());
    assert_eq!(sleep_now(&f, "s1").outcome, "slept");
    wake::run_with(&f.ledger, f.root(), "s1", Source::Startup);
    let mut note = sample_note(6);
    note.next = Some("write the report".into());
    write_local_seed(&f, "s1", Some(note), Vec::new());
    assert_eq!(sleep_now(&f, "s1").outcome, "slept");
    // #41 D: the re-end hands the note's texts over whole -- the first sleep's `origin`
    // copies are superseded in the fold, so the earlier texts do not pile up open.
    assert_eq!(
        texts_of(&sleeps(&f)[1]),
        [
            "next: write the report",
            "promised: report back by five",
            "waiting: the review",
        ]
    );
    let folded = handoff::fold(f.events(), now_ns());
    let open: Vec<String> = folded
        .items
        .iter()
        .filter(|i| i.state == handoff::ItemState::Open)
        .map(|i| i.text.clone())
        .collect();
    assert_eq!(
        open,
        [
            "next: write the report".to_string(),
            "promised: report back by five".to_string(),
            "waiting: the review".to_string(),
        ]
    );
}

#[test]
fn hook_sleep_takes_the_database_note_only_when_the_local_file_neither_has_nor_cleared_one() {
    // No local file at all.
    let f = Fixture::new();
    db_note_event(&f, "s1", &sample_note(5));
    assert_eq!(sleep_now(&f, "s1").outcome, "slept");
    assert_eq!(texts_of(&sleeps(&f)[0]), NOTE_TEXTS);

    // A local file that merely lacks the note.
    let f = Fixture::new();
    db_note_event(&f, "s1", &sample_note(5));
    write_local_seed(&f, "s1", None, Vec::new());
    assert_eq!(sleep_now(&f, "s1").outcome, "slept");
    assert_eq!(texts_of(&sleeps(&f)[0]), NOTE_TEXTS);

    // An explicit clear hides the database note.
    let f = Fixture::new();
    db_note_event(&f, "s1", &sample_note(5));
    let mut cleared = Seed {
        note_cleared_at_ns: Some(9),
        project: None,
        ..Seed::default()
    };
    seed_store::write_seed(&f.seed_base, "s1", &mut cleared).unwrap();
    // The sleep hands nothing over; it ends the note the database still shows.
    assert_eq!(sleep_now(&f, "s1").outcome, "slept");
    assert!(sleeps(&f)[0].items.is_none());
}

#[test]
fn hook_sleep_join_timeout_still_resolves_the_note_from_the_local_file() {
    let f = Fixture::new();
    db_note_event(&f, "s-timeout", &sample_note(5));
    let local = Note {
        doing: Some("the local one".into()),
        written_at_ns: 6,
        ..Note::default()
    };
    write_local_seed(&f, "s-timeout", Some(local), Vec::new());
    with_seed_delay("s-timeout", 4_000, || {
        assert_eq!(sleep_now(&f, "s-timeout").outcome, "slept");
    });
    assert_eq!(texts_of(&sleeps(&f)[0]), ["doing: the local one"]);
}

// ---------------------------------------------------------------------------------------------
// hook-wake with an unreadable database still shows the local note (NUC #8653)
// ---------------------------------------------------------------------------------------------

fn wake_context(bin: &Bin, harness: &str, source: &str, envs: &[(&str, &str)]) -> String {
    let payload = json!({
        "hook_event_name": "SessionStart", "session_id": " s-bin ",
        "source": source, "cwd": bin.root,
    })
    .to_string();
    let mut envs = envs.to_vec();
    let tz = std::env::var("TZ").ok();
    if let Some(tz) = &tz {
        envs.push(("TZ", tz));
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_cort"));
    command
        .args(["hook-wake", "--harness", harness])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", bin.root.parent().unwrap())
        .env("CORT_MEMORY_DIR", &bin.data)
        .env("CORT_CACHE_DIR", &bin.cache)
        .env("CORT_MACHINE_ID", "seed-test")
        .envs(envs)
        .current_dir(&bin.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string()
}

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

/// The note section's full display lines (every field, `doing` first -- not the sleep's
/// handover texts, which are [`NOTE_TEXTS`]).
const NOTE_SECTION_TEXTS: [&str; 4] = [
    "doing: building the cap",
    "next: run the gate",
    "promised: report back by five",
    "waiting: the review",
];

fn note_from_local() -> String {
    format!(
        "note (written {}) (from the local file; database unreadable):\n{}",
        expected_hhmm(NOTE_AT_NS),
        NOTE_SECTION_TEXTS.join("\n")
    )
}

const NOTE_AT_NS: i64 = 1_800_000_000_000_000_000;

#[test]
fn binary_hook_wake_prints_the_local_note_when_the_database_read_fails() {
    let bin = Bin::new();
    bin.configure("https://127.0.0.1:1");
    bin_seed(
        &bin,
        "s-bin",
        &mut Seed {
            note: Some(sample_note(NOTE_AT_NS)),
            zoned_out_at_ns: Some(NOTE_AT_NS),
            items: vec![bg_item("t1", "background t1: running")],
            ..Seed::default()
        },
    );
    // Which transport word a refused port earns is the machine's business, not this test's.
    let failed = wake_context(&bin, "claude-code", "startup", &[]);
    assert!(failed.starts_with("wake: unavailable (remote_"), "{failed}");
    assert!(!failed.contains('\n'), "{failed}");
    for source in ["compact", "resume"] {
        assert_eq!(
            wake_context(&bin, "claude-code", source, &[]),
            format!("{failed}\n{}", note_from_local()),
            "{source}: the note, and no zonein view"
        );
    }
    // A new session has no note, and the gate is the zonein view's.
    for text in [
        wake_context(&bin, "claude-code", "clear", &[]),
        wake_context(&bin, "codex", "compact", &[]),
    ] {
        assert_eq!(text, failed);
    }
    // The database that cannot even be opened.
    let dir = bin.root.to_str().unwrap();
    let text = wake_context(
        &bin,
        "claude-code",
        "compact",
        &[("CORT_TEST_WAKE_SQLITE_DB", dir)],
    );
    assert!(text.starts_with("wake: unavailable ("), "{text}");
    assert!(text.ends_with(&note_from_local()), "{text}");
    // The usage rows (§7): only a compact under the gate carries the note fields --
    // note 1 with its age when the local note printed, nothing otherwise. The rows in
    // call order: startup, compact, resume, clear, codex compact, sqlite-open compact.
    let rows = bin.rows("hook-wake");
    assert_eq!(rows.len(), 6, "{rows:?}");
    assert!(rows[0].get("note").is_none(), "startup: {}", rows[0]);
    assert_eq!(rows[1]["note"], json!(1), "compact: {}", rows[1]);
    assert!(
        rows[1]["note_age_s"].as_i64().is_some_and(|age| age >= 0),
        "compact: {}",
        rows[1]
    );
    assert!(
        rows[2].get("note").is_none(),
        "resume: the §7 note fields are compact's: {}",
        rows[2]
    );
    assert!(rows[3].get("note").is_none(), "clear: {}", rows[3]);
    assert!(rows[4].get("note").is_none(), "codex compact: {}", rows[4]);
    assert_eq!(rows[5]["note"], json!(1), "sqlite open: {}", rows[5]);
    assert!(
        rows[5]["note_age_s"].as_i64().is_some_and(|age| age >= 0),
        "sqlite open: {}",
        rows[5]
    );
}

#[test]
fn binary_hook_wake_adds_nothing_without_a_local_note_or_without_a_database() {
    let bin = Bin::new();
    bin_seed(
        &bin,
        "s-bin",
        &mut Seed {
            note: Some(sample_note(NOTE_AT_NS)),
            ..Seed::default()
        },
    );
    // Not configured is an absent database, not a failed read.
    assert_eq!(
        wake_context(&bin, "claude-code", "compact", &[]),
        "wake: unavailable (not_configured); run cort wake"
    );
    let rows = bin.rows("hook-wake");
    assert!(
        rows[0].get("note").is_none(),
        "not_configured carries no note fields: {}",
        rows[0]
    );
    // A failed read with no local note says nothing about a note it cannot know.
    bin.configure("https://127.0.0.1:1");
    bin_seed(&bin, "s-bin", &mut Seed::default());
    let text = wake_context(&bin, "claude-code", "compact", &[]);
    assert!(text.starts_with("wake: unavailable (remote_"), "{text}");
    assert!(!text.contains('\n'), "{text}");
    // §7 on compact with no note: note 0, and note_age_s left out.
    let rows = bin.rows("hook-wake");
    assert_eq!(rows[1]["note"], json!(0), "no local note: {}", rows[1]);
    assert!(
        rows[1].get("note_age_s").is_none(),
        "no local note: {}",
        rows[1]
    );
}

/// A binary whose only seed is the local note: every `unreadable` wiring point below
/// answers it with that note and the §7 row (note 1, an age), so changing any one point
/// back to a plain `unavailable` fails its own test.
fn bin_with_local_note() -> Bin {
    let bin = Bin::new();
    bin_seed(
        &bin,
        "s-bin",
        &mut Seed {
            note: Some(sample_note(NOTE_AT_NS)),
            ..Seed::default()
        },
    );
    bin
}

fn assert_unreadable_note(bin: &Bin, first_line: &str) {
    assert_eq!(
        wake_context(bin, "claude-code", "compact", &[]),
        format!("{first_line}\n{}", note_from_local())
    );
    let row = last_row(bin, "hook-wake");
    assert_eq!(row["note"], json!(1), "{row}");
    assert!(
        row["note_age_s"].as_i64().is_some_and(|age| age >= 0),
        "{row}"
    );
}

#[test]
fn binary_hook_wake_prints_the_local_note_when_the_config_is_unreadable() {
    let bin = bin_with_local_note();
    // A config file that exists but does not decode: `session_config` errs, it is not
    // the absent-config (`not_configured`) case.
    fs::create_dir_all(&bin.data).unwrap();
    fs::write(bin.data.join("turso-memory.json"), "not json").unwrap();
    assert_unreadable_note(&bin, "wake: unavailable (failed); run cort wake");
}

#[test]
fn binary_hook_wake_prints_the_local_note_when_project_resolution_fails() {
    let bin = bin_with_local_note();
    bin.configure("https://127.0.0.1:1");
    // Git itself fails here, and not with "not a git repository": a config line no
    // version can parse. (An empty origin URL is no such case: git 2.34 prints an empty
    // line for it, while CI's newer git resolves it to something else.)
    let config = bin.root.join(".git/config");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str("\n[broken\n");
    fs::write(&config, text).unwrap();
    assert_unreadable_note(&bin, "wake: unavailable (failed); run cort wake");
}

#[test]
fn binary_hook_wake_prints_the_local_note_when_the_ledger_cannot_be_built() {
    let bin = bin_with_local_note();
    // A scheme `RemoteDb::new` refuses: the ledger build fails before any transport
    // runs, unlike the refused-port pipeline case above.
    bin.configure("http://127.0.0.1:1");
    assert_unreadable_note(
        &bin,
        "wake: unavailable (remote_unreachable); run cort wake",
    );
}
// ---------------------------------------------------------------------------------------------
// #41 A: the ended markers -- a failed or unknown end-of-session write keeps them, and
// the next non-headless hook-wake on the same machine for the same project re-sends the
// sleep exactly once, by the marker's own event id.
// ---------------------------------------------------------------------------------------------

/// The default side reads every `run_with_seed` caller here passes (§6: a seam never
/// spawns).
fn skipped_sides() -> cort::zonein::SideReads {
    cort::zonein::SideReads::Provided(
        cort::zonein::ScanInput::default(),
        cort::zonein::BoardView::skipped(),
    )
}

fn text(result: &wake::WakeResult) -> &str {
    result.text.as_deref().expect("a brief was printed")
}

/// A fixture whose session "s-worker" has a local seed (note and item) and a held lease,
/// and whose hook-sleep against `fail_writes_ledger` writes no handoff row: the ended
/// marker and the local seed file stay behind.
#[test]
fn an_unstored_sleep_keeps_the_marker_and_the_next_wake_stores_it_once() {
    let f = Fixture::new();
    let note = sample_note(5);
    let items = vec![bg_item("t1", "background t1: carried")];
    write_local_seed(&f, "s-worker", Some(note), items);
    let ledger = fail_writes_ledger(&f);
    let res = wake::run_sleep_with_seed(
        &ledger,
        f.root(),
        "s-worker",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "remote_unreachable");
    // Both the marker and the local seed file stayed.
    let marker =
        seed_store::read_ended_marker(&f.seed_base, "s-worker").expect("the ended marker stays");
    assert!(f.local_seed("s-worker").is_some(), "the seed file stays");

    // A marker this young may belong to a hook-sleep still running: left alone.
    next_wake(&f, "s-early");
    assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_some());
    assert!(f.events().iter().all(|e| e.kind != EventKind::Sleep));
    age_marker(&f, "s-worker");

    // The next non-headless hook-wake on this machine for this project re-sends the sleep
    // from the marker plus the seed file, under the marker's own event id -- and this
    // brief already shows the items it landed.
    let result = wake::run_with_seed(
        &f.ledger,
        f.root(),
        "s-next",
        Source::Startup,
        &f.seed_base,
        skipped_sides(),
    );
    let t = text(&result);
    assert!(t.contains("handoff: 4 open items from sleeps:"), "{t}");
    assert!(t.contains(" next: run the gate (from s-worker/"), "{t}");
    assert!(t.contains(" promised: report back by five ("), "{t}");
    assert!(t.contains(" waiting: the review ("), "{t}");
    assert!(t.contains(" background t1: carried ("), "{t}");

    let project = memory_store::project(f.root()).unwrap();
    let events = f.events();
    let sleep = events
        .iter()
        .find(|e| e.kind == EventKind::Sleep)
        .expect("the re-sent sleep");
    assert_eq!(sleep.id, marker.event_id);
    assert_eq!(sleep.role.as_deref(), Some(cort::handoff::NO_ROLE));
    assert_eq!(sleep.session.as_deref(), Some("s-worker"));
    let texts: Vec<&str> = sleep
        .items
        .as_ref()
        .unwrap()
        .iter()
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(
        texts,
        [
            "next: run the gate",
            "promised: report back by five",
            "waiting: the review",
            "background t1: carried",
        ]
    );
    for item in sleep.items.as_ref().unwrap() {
        assert_eq!(
            item.origin.as_deref(),
            Some(if item.text.starts_with("background ") {
                "seed"
            } else {
                "note"
            })
        );
    }
    // Stored: the marker and the seed file are gone.
    assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_none());
    assert!(f.local_seed("s-worker").is_none());

    // A second wake re-sends nothing: the marker is gone.
    let sleeps_before = f
        .events()
        .into_iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .count();
    wake::run_with_seed(
        &f.ledger,
        f.root(),
        "s-next-2",
        Source::Startup,
        &f.seed_base,
        skipped_sides(),
    );
    let sleeps_after = f
        .events()
        .into_iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .count();
    assert_eq!(sleeps_after, sleeps_before, "stored exactly once");
    let _ = project;
}

/// The resumed session's own marker stands down while its seed file stays live (#41 A):
/// the wake that starts under the same session id deletes the marker and keeps the seed.
#[test]
fn a_resumed_sessions_own_marker_is_deleted_and_its_seed_kept() {
    let f = Fixture::new();
    let note = sample_note(5);
    let items = vec![bg_item("t1", "background t1: carried")];
    write_local_seed(&f, "s-worker", Some(note), items);
    let ledger = fail_writes_ledger(&f);
    let res = wake::run_sleep_with_seed(
        &ledger,
        f.root(),
        "s-worker",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(res.outcome, "remote_unreachable");
    assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_some());
    assert!(f.local_seed("s-worker").is_some());

    // The same session id wakes again: no sleep is re-sent (the marker was deleted, not
    // stored), and the local seed file survives for the resumed session.
    let result = wake::run_with_seed(
        &f.ledger,
        f.root(),
        "s-worker",
        Source::Startup,
        &f.seed_base,
        skipped_sides(),
    );
    let _ = text(&result);
    assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_none());
    assert!(f.local_seed("s-worker").is_some(), "the seed stays live");
    assert!(
        f.events().into_iter().all(|e| e.kind != EventKind::Sleep),
        "no sleep was re-sent for the resumed session"
    );
}

/// Makes the marker old enough that no `hook-sleep` can still be running for it.
fn age_marker(f: &Fixture, session: &str) {
    let mut marker = seed_store::read_ended_marker(&f.seed_base, session).expect("a marker");
    marker.ended_at_ns -= 10_000_000_000;
    seed_store::write_ended_marker(&f.seed_base, &marker).unwrap();
}

fn next_wake(f: &Fixture, session: &str) -> String {
    text(&wake::run_with_seed(
        &f.ledger,
        f.root(),
        session,
        Source::Startup,
        &f.seed_base,
        skipped_sides(),
    ))
    .to_string()
}

fn end_with(f: &Fixture, ledger: &Ledger, session: &str, transcript: Option<&Path>) -> String {
    match wake::run_sleep_with_seed(
        ledger,
        f.root(),
        session,
        None,
        "claude-code",
        &f.opts(transcript.map(Path::to_path_buf), None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    ) {
        Ok(result) => result.outcome.to_string(),
        Err(error) => format!("{error:?}"),
    }
}

/// Ends `session` through the seed path against the working ledger.
fn end_session(f: &Fixture, session: &str) -> wake::HookEndResult {
    wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        session,
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap()
}

fn open_texts(f: &Fixture) -> Vec<String> {
    let mut texts: Vec<String> = handoff::fold(f.events(), i128::from(i64::MAX))
        .items
        .into_iter()
        .filter(|item| item.state == handoff::ItemState::Open && item.from_sleep)
        .map(|item| item.text)
        .collect();
    texts.sort();
    texts
}

/// A re-sent sleep is built without reading the database, so it must not close the snap
/// items only the database holds: they are handed over beside it, under their own ids.
#[test]
fn a_re_sent_sleep_keeps_the_ended_sessions_snap_items_open() {
    let f = Fixture::new();
    f.snap("s-worker", &["snapped work"]);
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    let ledger = fail_writes_ledger(&f);
    wake::run_sleep_with_seed(
        &ledger,
        f.root(),
        "s-worker",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    age_marker(&f, "s-worker");
    let result = wake::run_with_seed(
        &f.ledger,
        f.root(),
        "s-next",
        Source::Startup,
        &f.seed_base,
        skipped_sides(),
    );
    let t = text(&result);
    assert_eq!(t.matches("snapped work").count(), 1, "shown once: {t}");
    assert_eq!(
        open_texts(&f),
        [
            "next: run the gate",
            "promised: report back by five",
            "snapped work",
            "waiting: the review"
        ]
    );
}

/// The re-sent sleep keeps the bound every automatic handover has.
#[test]
fn a_re_sent_sleep_is_capped_like_every_other() {
    let f = Fixture::new();
    let items = (0..65)
        .map(|n| bg_item(&format!("t{n}"), &format!("background t{n}: work")))
        .collect();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), items);
    wake::run_sleep_with_seed(
        &fail_writes_ledger(&f),
        f.root(),
        "s-worker",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    age_marker(&f, "s-worker");
    wake::run_with_seed(
        &f.ledger,
        f.root(),
        "s-next",
        Source::Startup,
        &f.seed_base,
        skipped_sides(),
    );
    let events = f.events();
    let sleep = events.iter().find(|e| e.kind == EventKind::Sleep).unwrap();
    assert_eq!(
        sleep.items.as_ref().unwrap().len(),
        cort::handoff::MAX_HANDOVER_ITEMS
    );
    assert_eq!(sleep.why.as_deref(), Some("8 items left out: cap 60"));
}

/// Resuming a session, looking, and closing it again writes no new note: what it handed
/// over before stays open, once. An explicit clear is what ends it.
#[test]
fn a_resume_that_writes_no_note_hands_the_earlier_one_over_again() {
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    assert_eq!(end_session(&f, "s-worker").outcome, "slept");
    let note = [
        "next: run the gate",
        "promised: report back by five",
        "waiting: the review",
    ];
    assert_eq!(open_texts(&f), note);

    end_session(&f, "s-worker");
    assert_eq!(open_texts(&f), note);

    let mut cleared = Seed {
        note_cleared_at_ns: Some(9),
        project: None,
        ..Seed::default()
    };
    seed_store::write_seed(&f.seed_base, "s-worker", &mut cleared).unwrap();
    end_session(&f, "s-worker");
    assert!(open_texts(&f).is_empty(), "{:?}", open_texts(&f));
}

fn resent_sleep(id: &str, session: &str, at: i128, items: Value) -> HandoffEvent {
    handoff::parse_event(
        &json!({
            "id": id, "kind": "sleep", "role": "dev", "session": session,
            "items": items, "recorded_at": at.to_string(), "handover": "local",
        })
        .to_string(),
    )
    .unwrap()
}

/// A note only the database holds survives a re-sent sleep that has none, and is adoptable.
#[test]
fn a_re_sent_sleep_without_a_note_hands_over_the_databases_note() {
    let note = sample_note(100);
    let events = vec![
        seed_event_with_note("1111000000000001", "dev", "s1", 100, &[], Some(&note)),
        resent_sleep(
            "2222000000000002",
            "s1",
            200,
            json!([{"text": "background t1: x", "status": "unhandled", "origin": "seed"}]),
        ),
    ];
    let folded = handoff::fold(events.clone(), 1_000);
    let open: Vec<&str> = folded
        .items
        .iter()
        .filter(|i| i.state == handoff::ItemState::Open)
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(open.len(), 4, "{open:?}");
    let id = &folded
        .items
        .iter()
        .find(|i| i.text == "next: run the gate")
        .unwrap()
        .id;
    let adopt = handoff::parse_event(
        &json!({"id": "3333000000000003", "kind": "adopt", "session": "s2", "item": id,
                "recorded_at": "300"})
        .to_string(),
    )
    .unwrap();
    let folded = handoff::fold([events, vec![adopt]].concat(), 1_000);
    assert!(folded.orphan_events.is_empty());
    assert!(folded
        .items
        .iter()
        .any(|i| i.text == "next: run the gate" && i.state == handoff::ItemState::Adopted));
}

/// A text another session took over stays closed when a re-sent sleep repeats it; one the
/// session took back itself after a resume is still its to hand over.
#[test]
fn a_re_sent_text_stays_closed_only_when_someone_else_settled_it() {
    let origin_sleep = |id: &str, at: i128| {
        handoff::parse_event(
            &json!({
                "id": id, "kind": "sleep", "role": "dev", "session": "s1",
                "items": [{"text": "next: ship", "status": "unhandled", "origin": "note"}],
                "recorded_at": at.to_string(),
            })
            .to_string(),
        )
        .unwrap()
    };
    for (adopter, open) in [("s2", 0), ("s1", 1)] {
        let adopt = handoff::parse_event(
            &json!({"id": "3333000000000003", "kind": "adopt", "session": adopter,
                    "item": "1111000000000001:0", "recorded_at": "200"})
            .to_string(),
        )
        .unwrap();
        let folded = handoff::fold(
            vec![
                origin_sleep("1111000000000001", 100),
                adopt,
                resent_sleep(
                    "2222000000000002",
                    "s1",
                    300,
                    json!([{"text": "next: ship", "status": "unhandled", "origin": "note"}]),
                ),
            ],
            1_000,
        );
        assert_eq!(
            folded
                .items
                .iter()
                .filter(|i| i.state == handoff::ItemState::Open)
                .count(),
            open,
            "adopted by {adopter}"
        );
    }
}

/// Items past the 7-day window are counted even when nothing newer is listed.
#[test]
fn items_older_than_the_window_are_counted_when_nothing_else_is_shown() {
    let f = Fixture::new();
    let event = sleep_event(
        "4444000000000004",
        "dev",
        "s1",
        now_ns() - 8 * 86_400_000_000_000,
    );
    f.insert_handoff(&event.id, &serde_json::to_value(&event).unwrap());
    let result = wake::run_with_seed(
        &f.ledger,
        f.root(),
        "s-next",
        Source::Startup,
        &f.seed_base,
        skipped_sides(),
    );
    let t = text(&result);
    assert!(
        t.contains("handoff: 1 open items older than 7 days; run cort handoff list"),
        "{t}"
    );
}

/// How [`Faulty`] treats a pipeline that writes a handoff.
#[derive(Clone, Copy)]
enum Fault {
    /// The insert commits and its answer is lost; so is the read-back's.
    LandsUnanswered,
    /// Each write statement alone answers with an SQL error.
    StatementFails,
    /// The insert never commits and its answer is lost; the read-back finds nothing.
    LostUnanswered,
}

struct Faulty {
    inner: Arc<SqliteTransport>,
    fault: Fault,
    lost: std::sync::atomic::AtomicBool,
}

impl Transport for Faulty {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        use std::sync::atomic::Ordering;
        let text = String::from_utf8_lossy(body).into_owned();
        let writes = text.contains("INSERT OR IGNORE");
        match self.fault {
            Fault::LandsUnanswered if writes || self.lost.load(Ordering::SeqCst) => {
                if writes {
                    self.inner.post(url, body, headers)?;
                    self.lost.store(true, Ordering::SeqCst);
                }
                let gone = SqliteTransport::new().unwrap();
                gone.fail_next_status(502);
                gone.post(url, body, headers)
            }
            Fault::LostUnanswered if writes => {
                let gone = SqliteTransport::new().unwrap();
                gone.fail_next_status(502);
                gone.post(url, body, headers)
            }
            Fault::StatementFails if writes => {
                let broken = text.replace("INSERT OR IGNORE", "INSERT OR NOTHING");
                self.inner.post(url, broken.as_bytes(), headers)
            }
            _ => self.inner.post(url, body, headers),
        }
    }
}

fn faulty_ledger(f: &Fixture, fault: Fault) -> Ledger {
    Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(Faulty {
            inner: f.inner.clone(),
            fault,
            lost: false.into(),
        }),
    )
    .unwrap()
}

/// Whatever became of the write, the next wake leaves exactly one open copy of each text.
#[test]
fn an_unanswered_or_refused_sleep_is_recovered_exactly_once() {
    for fault in [
        Fault::LandsUnanswered,
        Fault::StatementFails,
        Fault::LostUnanswered,
    ] {
        let f = Fixture::new();
        f.snap("s-worker", &["snapped work"]);
        write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
        let outcome = end_with(&f, &faulty_ledger(&f, fault), "s-worker", None);
        assert!(!outcome.contains("slept"), "{outcome}");
        assert!(
            seed_store::read_ended_marker(&f.seed_base, "s-worker").is_some(),
            "{outcome}"
        );
        assert!(f.local_seed("s-worker").is_some(), "{outcome}");
        age_marker(&f, "s-worker");
        next_wake(&f, "s-next");
        assert_eq!(
            open_texts(&f),
            [
                "next: run the gate",
                "promised: report back by five",
                "snapped work",
                "waiting: the review"
            ]
        );
        assert_eq!(sleeps(&f).len(), 1);
        assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_none());
        assert!(f.local_seed("s-worker").is_none());
    }
}

/// Work only the transcript showed survives a failed write, whether another session's wake
/// sends the finished sleep again or the session itself resumes.
#[test]
fn work_only_the_transcript_showed_survives_a_failed_write() {
    for resumes in [false, true] {
        let f = Fixture::new();
        let transcript = f.write_transcript("t.jsonl", &bg_pair("u1", "t1", "fresh job"));
        end_with(
            &f,
            &fail_writes_ledger(&f),
            "s-worker",
            Some(transcript.as_path()),
        );
        age_marker(&f, "s-worker");
        if resumes {
            next_wake(&f, "s-worker");
            assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_none());
            end_session(&f, "s-worker");
        } else {
            next_wake(&f, "s-next");
        }
        assert_eq!(
            open_texts(&f),
            ["background t1: fresh job"],
            "resumes: {resumes}"
        );
    }
}

/// An end that could not read replaces nothing it does not know: the earlier background task
/// and the new one are both open, once.
#[test]
fn a_local_only_end_keeps_the_background_work_handed_over_earlier() {
    let f = Fixture::new();
    write_local_seed(
        &f,
        "s-worker",
        None,
        vec![bg_item("t1", "background t1: one")],
    );
    end_session(&f, "s-worker");
    let local = resent_sleep(
        "2222000000000002",
        "s-worker",
        now_ns(),
        json!([{"text": "background t2: two", "status": "unhandled", "origin": "seed"}]),
    );
    f.insert_handoff(&local.id, &serde_json::to_value(&local).unwrap());
    assert_eq!(open_texts(&f), ["background t1: one", "background t2: two"]);
}

/// A local file that lacks a task the database seed holds does not end that task.
#[test]
fn an_end_hands_over_a_task_only_the_database_seed_holds() {
    let f = Fixture::new();
    f.insert_handoff(
        "1111000000000001",
        &json!({"id": "1111000000000001", "kind": "seed", "role": "dev", "session": "s-worker",
                "items": [{"kind": "background", "id": "t1", "text": "background t1: only there"}],
                "recorded_at": (now_ns() - 60_000_000_000).to_string()}),
    );
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    end_session(&f, "s-worker");
    assert!(open_texts(&f).contains(&"background t1: only there".to_string()));
}

/// A local file that does not parse is neither removed nor replaced, and keeps its marker.
#[test]
fn an_unreadable_local_file_is_kept_with_its_marker() {
    for fails in [false, true] {
        let f = Fixture::new();
        write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
        let path = seed_store::seed_path(&f.seed_base, "s-worker");
        fs::write(&path, "{ damaged").unwrap();
        let broken = fail_writes_ledger(&f);
        end_with(
            &f,
            if fails { &broken } else { &f.ledger },
            "s-worker",
            None,
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ damaged");
        assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_some());
        age_marker(&f, "s-worker");
        next_wake(&f, "s-next");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ damaged");
    }
}

/// A note whose file did not read when its session ended is handed over once it reads again,
/// whether or not that end's own write landed, and beside the work the end did hand over.
#[test]
fn a_note_unreadable_at_the_end_is_handed_over_when_it_reads_again() {
    let cases = [(false, true), (true, true), (true, false)].map(|(fails, recovers_first)| {
        let f = Fixture::new();
        f.snap("s-worker", &["snap work"]);
        write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
        let path = seed_store::seed_path(&f.seed_base, "s-worker");
        let note = fs::read_to_string(&path).unwrap();
        fs::write(&path, "{ damaged").unwrap();
        let broken = fail_writes_ledger(&f);
        end_with(
            &f,
            if fails { &broken } else { &f.ledger },
            "s-worker",
            None,
        );
        (fails, recovers_first, f, path, note)
    });
    // Past the ending hook's own lifetime, in real time: the second hand-over is recorded just
    // after the first, so shifting one timestamp would put them out of order.
    std::thread::sleep(Duration::from_millis(6100));
    for (fails, recovers_first, f, path, note) in cases {
        if recovers_first {
            fs::write(&path, &note).unwrap();
        }
        // The first wake settles the end itself; the note is still on this machine.
        next_wake(&f, "s-next");
        assert_eq!(open_texts(&f), ["snap work"]);
        assert!(path.exists() && seed_store::read_ended_marker(&f.seed_base, "s-worker").is_some());
        if !recovers_first {
            next_wake(&f, "s-next-2");
            assert_eq!(open_texts(&f), ["snap work"], "still unreadable");
            assert_eq!(fs::read_to_string(&path).unwrap(), "{ damaged");
            fs::write(&path, &note).unwrap();
        }
        for reader in ["s-later", "s-latest"] {
            next_wake(&f, reader);
            assert_eq!(
                open_texts(&f),
                [
                    "next: run the gate",
                    "promised: report back by five",
                    "snap work",
                    "waiting: the review"
                ],
                "fails: {fails}, recovers first: {recovers_first}"
            );
        }
        assert!(!path.exists());
        assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_none());
    }
}

/// An end that cannot say its sleep lacks the unread file's note does not store that sleep: the
/// next wake would otherwise take the file for handed over.
#[test]
fn an_unread_file_whose_marker_cannot_be_updated_stores_no_sleep() {
    let f = Fixture::new();
    f.snap("s-worker", &["snap work"]);
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    let path = seed_store::seed_path(&f.seed_base, "s-worker");
    fs::write(&path, "{ damaged").unwrap();
    // The marker directory refuses every write, the first marker's included.
    let ended = f.seed_base.join("ended");
    let _ = fs::remove_dir_all(&ended);
    fs::write(&ended, "").unwrap();
    end_session(&f, "s-worker");
    assert!(sleeps(&f).is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), "{ damaged");
}

/// A damaged marker never reaches the shared database, where one bad row would fail the
/// project's whole read; a copy under another name is not a marker at all.
#[test]
fn a_damaged_marker_is_never_sent() {
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    end_with(&f, &fail_writes_ledger(&f), "s-worker", None);
    age_marker(&f, "s-worker");
    let good = seed_store::read_ended_marker(&f.seed_base, "s-worker").unwrap();
    let path = seed_store::ended_path(&f.seed_base, "s-worker");
    fs::copy(
        &path,
        seed_store::ended_dir(&f.seed_base).join(".tmp.1.1.tmp"),
    )
    .unwrap();
    fs::copy(&path, seed_store::ended_dir(&f.seed_base).join("copy.json")).unwrap();
    assert_eq!(seed_store::ended_markers(&f.seed_base).len(), 1);
    let mut no_id = good.clone();
    no_id.event_id = String::new();
    let mut bad_event = good.clone();
    bad_event.event.as_mut().unwrap().role = None;
    let mut upper = good.clone();
    upper.event_id = "ABCDEF0123456789".into();
    upper.event.as_mut().unwrap().id = upper.event_id.clone();
    for bad in [no_id, bad_event, upper] {
        seed_store::write_ended_marker(&f.seed_base, &bad).unwrap();
        next_wake(&f, "s-next");
        assert!(f.events().is_empty(), "{bad:?}");
        assert!(f.local_seed("s-worker").is_some());
    }
}

/// A wake that sent an older end must not remove the marker of a newer one.
#[test]
fn a_marker_is_removed_only_for_the_end_that_was_stored() {
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    end_with(&f, &fail_writes_ledger(&f), "s-worker", None);
    assert!(!seed_store::remove_ended_marker_of(
        &f.seed_base,
        "s-worker",
        "0000000000000000"
    ));
    let id = seed_store::read_ended_marker(&f.seed_base, "s-worker")
        .unwrap()
        .event_id;
    assert!(seed_store::remove_ended_marker_of(
        &f.seed_base,
        "s-worker",
        &id
    ));
}

/// A manual `cort sleep` says nothing about the note, so it closes none of it; the session's
/// own automatic end does.
#[test]
fn a_manual_sleep_does_not_close_the_earlier_note() {
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    end_session(&f, "s-worker");
    cort::handoff_store::sleep_with(
        f.root(),
        cort::handoff_store::SleepArgs {
            session: "s-worker".into(),
            items: vec![cort::handoff::HandoffItem {
                text: "unrelated".into(),
                probe: None,
                until: None,
                status: Some("done".into()),
                why: None,
                origin: None,
            }],
            harness: None,
        },
        &f.ledger,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    assert_eq!(
        open_texts(&f),
        [
            "next: run the gate",
            "promised: report back by five",
            "waiting: the review"
        ]
    );
}

/// A background task handed over once is handed over again by a later end that did not see
/// it, and dropped by one whose transcript shows it finished.
#[test]
fn an_earlier_background_item_stays_until_the_transcript_shows_it_ended() {
    let f = Fixture::new();
    write_local_seed(
        &f,
        "s-worker",
        None,
        vec![bg_item("t1", "background t1: long build")],
    );
    end_session(&f, "s-worker");
    end_session(&f, "s-worker");
    assert_eq!(open_texts(&f), ["background t1: long build"]);
    let transcript = f.seed_base.join("transcript.jsonl");
    fs::write(&transcript, task_end_line("t1")).unwrap();
    end_with(&f, &f.ledger, "s-worker", Some(&transcript));
    assert!(open_texts(&f).is_empty(), "{:?}", open_texts(&f));
}

fn task_end_line(id: &str) -> String {
    let line = json!({
        "type": "user", "isMeta": false,
        "message": {"role": "user", "content": format!(
            "<task-notification>\n<task-id>{id}</task-id>\n<output-file>/tmp/o</output-file>\n<status>completed</status>\n<summary>Background task ended</summary>\n</task-notification>")},
        "origin": {"kind": "task-notification", "producer": "session-task"},
        "promptSource": "system", "turnOrigin": "task-notification",
        "timestamp": "2026-12-28T00:00:00.000Z",
    });
    format!("{line}\n")
}

/// A task handed over, then seen to end by a compaction, is not handed over again once its end
/// has left the transcript window; one nobody saw end still is (#43).
#[test]
fn a_task_seen_to_end_at_a_compaction_is_not_handed_over_again() {
    let f = Fixture::new();
    let items = vec![
        bg_item("t1", "background t1: long build"),
        bg_item("t2", "background t2: soak test"),
    ];
    write_local_seed(&f, "s-worker", None, items);
    end_session(&f, "s-worker");
    assert_eq!(open_texts(&f).len(), 2);
    // Resumed: t1 ends, and a compaction reads that.
    let transcript = f.seed_base.join("transcript.jsonl");
    fs::write(&transcript, task_end_line("t1")).unwrap();
    wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s-worker",
        "claude-code",
        &f.opts(Some(transcript.clone()), Some("auto")),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .unwrap();
    // The end is out of the window for this end and every later one.
    fs::write(&transcript, "").unwrap();
    for _ in 0..2 {
        end_with(&f, &f.ledger, "s-worker", Some(&transcript));
        assert_eq!(open_texts(&f), ["background t2: soak test"]);
    }
}

/// A note the session took back itself is still its own to hand over.
#[test]
fn a_note_adopted_by_its_own_session_is_handed_over_again() {
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    end_session(&f, "s-worker");
    let id = format!("{}:0", sleeps(&f)[0].id);
    let body = json!({"id": "3333000000000003", "kind": "adopt", "session": "s-worker",
        "item": id, "recorded_at": now_ns().to_string()});
    f.insert_handoff("3333000000000003", &body);
    assert_eq!(open_texts(&f).len(), 2);
    end_session(&f, "s-worker");
    assert_eq!(
        open_texts(&f),
        [
            "next: run the gate",
            "promised: report back by five",
            "waiting: the review"
        ]
    );
}

/// The local-only sleep honours a clear, repeats no text the snap holds, and closes the older
/// copy of a note it takes from the database.
#[test]
fn a_local_only_sleep_neither_revives_a_cleared_note_nor_doubles_a_text() {
    let note = sample_note(100);
    let open = |events: Vec<HandoffEvent>| -> Vec<String> {
        handoff::fold(events, 1_000)
            .items
            .into_iter()
            .filter(|i| i.state == handoff::ItemState::Open)
            .map(|i| i.text)
            .collect()
    };
    let seed = seed_event_with_note("1111000000000001", "dev", "s1", 100, &[], Some(&note));
    let mut cleared = resent_sleep("2222000000000002", "s1", 200, json!([]));
    cleared.note_cleared = Some(true);
    assert!(open(vec![seed.clone(), cleared]).is_empty());

    let snap = snap_event("4444000000000004", "dev", "s1", 100, &["next: ship"]);
    let same = resent_sleep(
        "2222000000000002",
        "s1",
        200,
        json!([{"text": "next: ship", "status": "unhandled", "origin": "note"}]),
    );
    assert_eq!(open(vec![snap, same]), ["next: ship"]);

    let mut earlier = resent_sleep(
        "5555000000000005",
        "s1",
        50,
        json!([{"text": "next: run the gate", "status": "unhandled", "origin": "note"}]),
    );
    earlier.handover = Some(handoff::HANDOVER_FULL.into());
    let bare = resent_sleep("2222000000000002", "s1", 200, json!([]));
    let texts = open(vec![earlier, seed, bare]);
    assert_eq!(
        texts.iter().filter(|t| *t == "next: run the gate").count(),
        1,
        "{texts:?}"
    );
}

/// A session that slept, resumed, wrote a note and then died shows as not closed.
#[test]
fn a_note_written_after_a_resume_is_visible_when_the_session_dies() {
    let folded = handoff::fold(
        vec![
            sleep_event("4444000000000004", "dev", "s1", 100),
            seed_event_with_note(
                "1111000000000001",
                "dev",
                "s1",
                200,
                &[],
                Some(&sample_note(200)),
            ),
        ],
        1_000,
    );
    let view = handoff::project_adoption(&folded, "s2", &handoff::Place::default(), 1_000);
    assert_eq!(view.not_closed.len(), 1);
    assert_eq!(view.not_closed[0].text.as_deref(), Some("run the gate"));
}

/// Many crashed sessions in one pane stay a bounded section.
#[test]
fn ended_sessions_are_capped_with_a_count() {
    let f = Fixture::new();
    for n in 0..30 {
        let mut event = snap_event(
            &format!("{n:016x}"),
            "dev",
            &format!("crash-{n:02}"),
            now_ns() - 1_000_000_000 * (n + 1),
            &["left behind"],
        );
        event.seat = Some("host/win".into());
        event.pane = Some("%1".into());
        f.insert_handoff(&event.id, &serde_json::to_value(&event).unwrap());
    }
    let result = wake::run_with_seed_place(
        &f.ledger,
        f.root(),
        "s-next",
        Source::Startup,
        &f.seed_base,
        skipped_sides(),
        &handoff::Place {
            seat: Some("host/win".into()),
            pane: Some("%1".into()),
        },
    );
    let t = text(&result);
    assert_eq!(t.matches("left behind").count(), 3, "{t}");
    assert!(
        t.contains("handoff: 27 more sessions ended without a sleep"),
        "{t}"
    );
}

/// The environment reaches the core through the real binary: an interactive end that cannot
/// reach the database leaves its marker and note, a dispatched one leaves neither.
#[test]
fn binary_hook_sleep_keeps_the_note_unless_the_run_was_dispatched() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    for (envs, kept) in [
        (vec![], true),
        (vec![("CLAUDE_CODE_ENTRYPOINT", "sdk-cli")], false),
        (vec![("CORT_WAKE_CLAIM", "0")], false),
    ] {
        let bin = Bin::new();
        bin.configure(&format!("https://127.0.0.1:{closed}"));
        let mut seed = Seed {
            note: Some(sample_note(5)),
            ..Seed::default()
        };
        bin_seed(&bin, "s-end", &mut seed);
        let payload = json!({
            "hook_event_name": "SessionEnd", "session_id": "s-end", "cwd": bin.root,
        })
        .to_string();
        let out = bin.run("hook-sleep", &payload, &envs);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(
            seed_store::read_ended_marker(&bin.data, "s-end").is_some(),
            kept,
            "{envs:?}"
        );
        assert_eq!(
            seed_store::read_seed(&bin.data, "s-end").is_some(),
            kept,
            "{envs:?}"
        );
    }
}

/// A session does not have to stand in its project when it compacts or ends, and may even stand
/// in another one (#44): its note names the project it was written for, and only the next session
/// there gets it. The background work of an end in another project stays with that one.
#[test]
fn binary_an_end_elsewhere_hands_the_note_to_the_project_it_was_written_for() {
    for in_another in [false, true] {
        let bin = Bin::new();
        bin.configure("https://127.0.0.1:1");
        let bare = bin.root.parent().unwrap().join("bare");
        fs::create_dir(&bare).unwrap();
        let project = memory_store::project(&bin.root).unwrap();
        // The session has since been seen in another project: the note is still this one's.
        let other = bin.root.parent().unwrap().join("other");
        fs::create_dir(&other).unwrap();
        git_origin(&other, "other");
        let other_id = memory_store::project(&other).unwrap();
        cort::project_candidates::record_session_project(&bin.data, "s-end", &other_id, &other);
        let mut seed = Seed {
            items: vec![bg_item("t1", "background t1: carried")],
            note: Some(sample_note(5)),
            project: Some(project.clone()),
            ..Seed::default()
        };
        bin_seed(&bin, "s-end", &mut seed);
        let ended_in = if in_another { &other } else { &bare };
        let payload = json!({"session_id": "s-end", "cwd": ended_in}).to_string();
        for hook in ["hook-snap", "hook-sleep"] {
            assert_eq!(bin.run(hook, &payload, &[]).status.code(), Some(0));
            let row = bin.rows(hook).pop().unwrap();
            assert!(
                row["hook"].as_str().unwrap().starts_with("remote_"),
                "{hook} looked for the database: {row}"
            );
        }
        let mut marker = seed_store::read_ended_marker(&bin.data, "s-end").expect("a marker");
        let ended_for = if in_another { &other_id } else { &project };
        assert_eq!(&marker.project, ended_for);
        marker.ended_at_ns -= 10_000_000_000;
        seed_store::write_ended_marker(&bin.data, &marker).unwrap();
        for mut note in seed_store::ended_markers(&bin.data) {
            if note.note_only {
                assert_eq!(note.project, project);
                note.ended_at_ns -= 10_000_000_000;
                seed_store::write_ended_marker(&bin.data, &note).unwrap();
            }
        }

        let db = bin.root.parent().unwrap().join("seam.db");
        let wake_in = |session: &str, root: &Path| {
            let start = json!({"session_id": session, "source": "startup", "cwd": root});
            let out = bin.run(
                "hook-wake",
                &start.to_string(),
                &[("CORT_TEST_WAKE_SQLITE_DB", db.to_str().unwrap())],
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let brief = wake_in("s-other", &other);
        assert!(!brief.contains("run the gate"), "{brief}");
        assert_eq!(brief.contains("background t1: carried"), in_another);
        let brief = wake_in("s-next", &bin.root);
        assert!(brief.contains("next: run the gate (from s-end/"), "{brief}");
        assert_eq!(brief.contains("background t1: carried"), !in_another);
        assert!(seed_store::read_seed(&bin.data, "s-end").is_none());
        assert!(seed_store::ended_markers(&bin.data).is_empty());
    }
}

/// A note whose project is unknown stays on this machine, whatever the session's record says: the
/// note may be older than the record. A dispatched run keeps nothing.
#[test]
fn binary_an_end_with_a_note_of_unknown_project_keeps_it_local() {
    for (envs, kept) in [(vec![], true), (vec![("CORT_WAKE_CLAIM", "0")], false)] {
        let bin = Bin::new();
        bin.configure("https://127.0.0.1:1");
        let bare = bin.root.parent().unwrap().join("bare");
        fs::create_dir(&bare).unwrap();
        let project = memory_store::project(&bin.root).unwrap();
        cort::project_candidates::record_session_project(&bin.data, "s-end", &project, &bin.root);
        let mut seed = Seed {
            note: Some(sample_note(5)),
            ..Seed::default()
        };
        bin_seed(&bin, "s-end", &mut seed);
        let payload = json!({"session_id": "s-end", "cwd": bare}).to_string();
        bin.run("hook-sleep", &payload, &envs);
        assert_eq!(bin.rows("hook-sleep")[0]["hook"], "no_project");
        let note = seed_store::read_seed(&bin.data, "s-end").and_then(|(seed, _)| seed.note);
        assert_eq!(note, kept.then(|| sample_note(5)), "{envs:?}");
        assert!(seed_store::read_ended_marker(&bin.data, "s-end").is_none());
    }
}

/// Background work with no note goes to the project recorded for the session, but only by a
/// record that names the session and whose root still has that project.
#[test]
fn binary_an_end_without_a_note_uses_only_a_sound_record() {
    for case in ["sound", "cleared elsewhere", "older cort", "moved"] {
        let bin = Bin::new();
        bin.configure("https://127.0.0.1:1");
        let bare = bin.root.parent().unwrap().join("bare");
        fs::create_dir(&bare).unwrap();
        let project = memory_store::project(&bin.root).unwrap();
        let recorded = if case == "moved" { "moved" } else { &project };
        cort::project_candidates::record_session_project(&bin.data, "s-end", recorded, &bin.root);
        if case == "older cort" {
            for entry in fs::read_dir(bin.data.join("session-projects")).unwrap() {
                let path = entry.unwrap().path();
                let mut body: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                body.as_object_mut().unwrap().remove("names_session");
                fs::write(&path, body.to_string()).unwrap();
            }
        }
        let mut seed = Seed {
            items: vec![bg_item("t1", "background t1: carried")],
            // The note cleared in another project does not claim this work for it.
            project: (case == "cleared elsewhere").then(|| "elsewhere".to_string()),
            ..Seed::default()
        };
        bin_seed(&bin, "s-end", &mut seed);
        let payload = json!({"session_id": "s-end", "cwd": bare}).to_string();
        bin.run("hook-sleep", &payload, &[]);
        let marker = seed_store::read_ended_marker(&bin.data, "s-end").map(|m| m.project);
        let sound = matches!(case, "sound" | "cleared elsewhere");
        assert_eq!(marker, sound.then_some(project), "{case}");
        assert!(
            seed_store::read_seed(&bin.data, "s-end").is_some(),
            "{case}"
        );
    }
}

/// claudecat's cache may know one project on this host; that says nothing about whose note this is.
#[test]
fn binary_an_end_never_takes_the_only_project_on_the_host_for_the_sessions() {
    let bin = Bin::new();
    bin.configure("https://127.0.0.1:1");
    let bare = bin.root.parent().unwrap().join("bare");
    let cache = bin.root.parent().unwrap().join("claudecat");
    fs::create_dir(&bare).unwrap();
    fs::create_dir(&cache).unwrap();
    // claudecat's cell order: host, session, window, dir, name, start, launcher, args, enabled,
    // updated_at, env, nudge, notify, squad, flagship, wake_on, group_name, aib_aliases.
    let row = json!([
        cort::measure::host_name(),
        "other",
        "claude",
        bin.root,
        "n",
        "",
        "",
        "",
        true,
        0,
        "",
        "",
        "",
        "",
        null,
        "",
        "",
        ""
    ]);
    fs::write(
        cache.join("fleet-sessions.json"),
        json!({"fetched_at": now_ns() / 1_000_000_000, "rows": [row]}).to_string(),
    )
    .unwrap();
    let mut seed = Seed {
        note: Some(sample_note(5)),
        ..Seed::default()
    };
    bin_seed(&bin, "s-end", &mut seed);
    let envs = [("CLAUDECAT_DATA_DIR", cache.to_str().unwrap())];
    let payload = json!({"session_id": "s-end", "source": "startup", "cwd": bare}).to_string();
    bin.run("hook-wake", &payload, &envs);
    // The wake read that project's brief by the guess, and did not record it.
    assert_ne!(bin.rows("hook-wake")[0]["hook"], "no_project");
    bin.run("hook-sleep", &payload, &envs);
    assert_eq!(bin.rows("hook-sleep")[0]["hook"], "no_project");
    assert!(seed_store::read_seed(&bin.data, "s-end").is_some());
    assert!(seed_store::read_ended_marker(&bin.data, "s-end").is_none());
}

/// A session that resumes where no project is known is live again: its old end is not replayed
/// over the note it writes next.
#[test]
fn binary_a_resume_with_no_known_project_stands_its_end_marker_down() {
    let bin = Bin::new();
    bin.configure("https://127.0.0.1:1");
    let bare = bin.root.parent().unwrap().join("bare");
    fs::create_dir(&bare).unwrap();
    let mut seed = Seed {
        note: Some(sample_note(5)),
        ..Seed::default()
    };
    bin_seed(&bin, "s-end", &mut seed);
    let ended = json!({"session_id": "s-end", "cwd": bin.root}).to_string();
    bin.run("hook-sleep", &ended, &[]);
    assert!(seed_store::read_ended_marker(&bin.data, "s-end").is_some());
    let marker = seed_store::read_ended_marker(&bin.data, "s-end").unwrap();
    let resumed = json!({"session_id": "s-end", "source": "resume", "cwd": bare}).to_string();
    bin.run("hook-wake", &resumed, &[]);
    assert_eq!(bin.rows("hook-wake")[0]["hook"], "no_project");
    assert!(seed_store::read_ended_marker(&bin.data, "s-end").is_none());
    // The same when the database is not configured at the moment.
    seed_store::write_ended_marker(&bin.data, &marker).unwrap();
    fs::remove_file(bin.data.join("turso-memory.json")).unwrap();
    bin.run("hook-wake", &resumed, &[]);
    assert_eq!(bin.rows("hook-wake")[1]["hook"], "not_configured");
    assert!(seed_store::read_ended_marker(&bin.data, "s-end").is_none());
    assert!(seed_store::read_seed(&bin.data, "s-end").is_some());
}

/// A cleared note is ended in the database too, although the end has nothing to hand over.
#[test]
fn an_end_after_a_clear_ends_the_databases_note() {
    let f = Fixture::new();
    let event = seed_event_with_note(
        "1111000000000001",
        "dev",
        "s-worker",
        now_ns() - 60_000_000_000,
        &[],
        Some(&sample_note(5)),
    );
    let mut body = serde_json::to_value(&event).unwrap();
    body["items"] = json!([]);
    f.insert_handoff(&event.id, &body);
    assert!(next_wake(&f, "s-next").contains("not closed:"));
    let mut cleared = Seed {
        note_cleared_at_ns: Some(9),
        project: None,
        ..Seed::default()
    };
    seed_store::write_seed(&f.seed_base, "s-worker", &mut cleared).unwrap();
    assert_eq!(end_session(&f, "s-worker").outcome, "slept");
    assert!(open_texts(&f).is_empty());
    assert!(!next_wake(&f, "s-next").contains("not closed:"));
}

/// The session resumes (its wake removes the marker) while its old `hook-sleep` still waits
/// for the database's answer.
struct ResumesDuringRead {
    inner: Arc<SqliteTransport>,
    base: PathBuf,
}

impl Transport for ResumesDuringRead {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        let answer = self.inner.post(url, body, headers);
        seed_store::remove_ended_marker(&self.base, "s-worker");
        answer
    }
}

#[test]
fn an_end_still_running_when_its_session_resumes_leaves_it_alone() {
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    let ledger = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(ResumesDuringRead {
            inner: f.inner.clone(),
            base: f.seed_base.clone(),
        }),
    )
    .unwrap();
    assert!(end_with(&f, &ledger, "s-worker", None).contains("noop"));
    assert!(sleeps(&f).is_empty());
    assert!(f.local_seed("s-worker").is_some());
    assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_none());
}

/// A marker past the seed lifetime is dropped, not sent.
#[test]
fn a_marker_older_than_a_week_is_dropped() {
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    end_with(&f, &fail_writes_ledger(&f), "s-worker", None);
    let mut marker = seed_store::read_ended_marker(&f.seed_base, "s-worker").unwrap();
    marker.ended_at_ns -= 8 * 86_400_000_000_000;
    seed_store::write_ended_marker(&f.seed_base, &marker).unwrap();
    next_wake(&f, "s-next");
    assert!(f.events().is_empty());
    assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_none());
}

/// A stored end takes away only the note file it accounts for: a note the session wrote after a
/// resume the marker did not see is still that session's own.
#[test]
fn a_re_sent_sleep_leaves_a_newer_note_alone() {
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    end_with(&f, &fail_writes_ledger(&f), "s-worker", None);
    let marker = seed_store::read_ended_marker(&f.seed_base, "s-worker").unwrap();
    assert!(marker.event.is_some(), "the end had read the database");
    age_marker(&f, "s-worker");
    let mut newer = sample_note(9);
    newer.next = Some("the next thing".to_string());
    write_local_seed(&f, "s-worker", Some(newer.clone()), Vec::new());
    next_wake(&f, "s-next");
    assert_eq!(sleeps(&f).len(), 1);
    assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_none());
    assert_eq!(f.local_seed("s-worker").unwrap().note, Some(newer));
}

/// Clearing one project's note leaves the note the session has in another.
#[test]
fn a_clear_in_another_project_does_not_drop_this_projects_note() {
    for sleep in [false, true] {
        let f = Fixture::new();
        f.insert_handoff(
            "aaaa000000000001",
            &json!({
                "id": "aaaa000000000001", "kind": "seed", "role": "(none)", "session": "s1",
                "items": [], "note": sample_note(500),
                "recorded_at": (now_ns() - 60_000_000_000).to_string(),
            }),
        );
        let mut seed = Seed {
            note_cleared_at_ns: Some(600),
            project: Some("elsewhere".to_string()),
            ..Seed::default()
        };
        seed_store::write_seed(&f.seed_base, "s1", &mut seed).unwrap();
        if sleep {
            end_session(&f, "s1");
            assert!(open_texts(&f).contains(&"next: run the gate".to_string()));
        } else {
            wake::run_snap_with_seed(
                &f.ledger,
                f.root(),
                "s1",
                "claude-code",
                &f.opts(None, None),
                Instant::now(),
                false,
                &cort::handoff::Place::default(),
            )
            .unwrap();
            let folded = handoff::fold(f.events(), i128::from(i64::MAX));
            let note = handoff::current_seed(&folded, "s1").and_then(|seed| seed.note);
            assert_eq!(note, Some(sample_note(500)));
        }
    }
}

/// The same when the end could not read the database and the next wake rebuilds the sleep.
#[test]
fn a_re_sent_sleep_carries_no_clear_from_another_project() {
    for (own, cleared) in [("elsewhere", None), ("here", Some(true))] {
        let f = Fixture::new();
        let here = memory_store::project(f.root()).unwrap();
        let mut seed = Seed {
            note_cleared_at_ns: Some(600),
            project: Some(if own == "here" { here } else { own.to_string() }),
            ..Seed::default()
        };
        seed_store::write_seed(&f.seed_base, "s-worker", &mut seed).unwrap();
        // The end got no further than its first marker.
        let marker = handoff::EndedMarker {
            session: "s-worker".to_string(),
            project: memory_store::project(f.root()).unwrap(),
            role: handoff::NO_ROLE.to_string(),
            seat: None,
            pane: None,
            ended_at_ns: i64::try_from(now_ns()).unwrap() - 10_000_000_000,
            harness: None,
            event_id: "2222000000000002".to_string(),
            event: None,
            seed_unread: false,
            seed_versions: None,
            note_only: false,
        };
        seed_store::write_ended_marker(&f.seed_base, &marker).unwrap();
        next_wake(&f, "s-next");
        assert_eq!(sleeps(&f)[0].note_cleared, cleared, "{own}");
    }
}

/// The sleeps of `project`, folded with everything else its ledger holds.
fn folded_in(f: &Fixture, project: &str) -> handoff::Handoffs {
    let events = f
        .sql(&format!(
            "SELECT body FROM project_handoffs WHERE project = '{project}'"
        ))
        .iter()
        .map(|row| handoff::parse_event(row[0]["value"].as_str().unwrap()).unwrap())
        .collect();
    handoff::fold(events, i128::from(i64::MAX))
}

fn open_in(f: &Fixture, project: &str) -> Vec<String> {
    folded_in(f, project)
        .items
        .into_iter()
        .filter(|item| item.state == handoff::ItemState::Open && item.from_sleep)
        .map(|item| item.text)
        .collect()
}

/// #44: an end in another project than the note's writes both: the note there, the snap items and
/// the background work here. A clear made there ends the note there, and only there.
#[test]
fn an_end_in_another_project_splits_the_note_from_the_work() {
    for cleared in [false, true] {
        let f = Fixture::new();
        let stored = json!({
            "id": "aaaa000000000001", "kind": "seed", "role": "(none)", "session": "s1",
            "note": sample_note(500),
            // Published by a compaction there; the end hands it over where the session ended.
            "items": [{"kind": "background", "id": "t1", "text": "background t1: carried"}],
            "recorded_at": (now_ns() - 60_000_000_000).to_string(),
        });
        f.sql(&format!(
            "INSERT INTO project_handoffs VALUES ('elsewhere', 'aaaa000000000001', '{}')",
            stored.to_string().replace('\'', "''")
        ));
        f.snap("s1", &["snapped here"]);
        let mut seed = Seed {
            items: vec![bg_item("t1", "background t1: carried")],
            note: (!cleared).then(|| Note {
                promised: vec!["the same".to_string(), "the same".to_string()],
                ..sample_note(500)
            }),
            note_cleared_at_ns: cleared.then_some(600),
            project: Some("elsewhere".to_string()),
            ..Seed::default()
        };
        seed_store::write_seed(&f.seed_base, "s1", &mut seed).unwrap();
        // Compaction publishes the work here and leaves the note where it is.
        wake::run_snap_with_seed(
            &f.ledger,
            f.root(),
            "s1",
            "claude-code",
            &f.opts(None, None),
            Instant::now(),
            false,
            &cort::handoff::Place::default(),
        )
        .unwrap();
        let here = memory_store::project(f.root()).unwrap();
        let published = handoff::current_seed(&folded_in(&f, &here), "s1").unwrap();
        assert_eq!((published.items.len(), published.note), (1, None));
        assert_eq!(f.local_seed("s1").unwrap().note, seed.note);

        assert_eq!(end_session(&f, "s1").outcome, "slept");
        assert_eq!(
            open_in(&f, &here),
            ["snapped here", "background t1: carried"]
        );
        let mut expected: Vec<String> = seed.note.iter().flat_map(|n| n.handover_texts()).collect();
        expected.dedup();
        assert_eq!(open_in(&f, "elsewhere"), expected);
        assert!(handoff::current_seed(&folded_in(&f, "elsewhere"), "s1").is_none());
        assert!(f.local_seed("s1").is_none());
        assert!(seed_store::ended_markers(&f.seed_base).is_empty());
    }
}

/// A resume stands the note's own marker down while the seed file still holds the note, and
/// leaves it when it is the only copy.
#[test]
fn a_resume_keeps_a_notes_own_marker_only_when_it_is_the_only_copy() {
    for file_left in [true, false] {
        let f = Fixture::new();
        let mut seed = Seed {
            note: Some(sample_note(500)),
            project: Some("elsewhere".to_string()),
            ..Seed::default()
        };
        seed_store::write_seed(&f.seed_base, "s1", &mut seed).unwrap();
        end_with(&f, &fail_writes_ledger(&f), "s1", None);
        assert_eq!(seed_store::ended_markers(&f.seed_base).len(), 2);
        if !file_left {
            let (_, bytes) = seed_store::read_seed(&f.seed_base, "s1").unwrap();
            assert!(seed_store::remove_if_unchanged(&f.seed_base, "s1", &bytes));
        }
        next_wake(&f, "s1");
        let left = seed_store::ended_markers(&f.seed_base);
        assert_eq!(left.len(), usize::from(!file_left));
        assert!(left.iter().all(|marker| marker.note_only));
    }
}

/// That only copy is not lost when the session next ends in the note's project, with no wake there
/// in between: it is stored with the newer end, in its own place in time. So it never displaces a
/// note handed over after it, and the work the first end gave another project is not repeated.
#[test]
fn an_end_in_the_notes_project_takes_in_the_note_an_earlier_end_left() {
    for newer_note in [false, true] {
        let f = Fixture::new();
        let here = memory_store::project(f.root()).unwrap();
        let at = now_ns() - 60_000_000_000;
        f.insert_handoff(
            "1111000000000001",
            &json!({
                "id": "1111000000000001", "kind": "seed", "role": "(none)", "session": "s1",
                "items": [{"kind": "background", "id": "t1", "text": "background t1: elsewhere"}],
                "recorded_at": (at - 1_000).to_string(),
            }),
        );
        if newer_note {
            let mut later = resent_sleep(
                "3333000000000003",
                "s1",
                at + 1_000,
                json!([{"text": "next: newer", "status": "unhandled", "origin": "note"}]),
            );
            later.handover = Some(handoff::HANDOVER_FULL.to_string());
            f.insert_handoff(&later.id, &serde_json::to_value(&later).unwrap());
        }
        let mut event = resent_sleep(
            "2222000000000002",
            "s1",
            at,
            json!([{"text": "next: run the gate", "status": "unhandled", "origin": "note"}]),
        );
        event.note_only = Some(true);
        let marker = handoff::EndedMarker {
            session: "s1".to_string(),
            project: here.clone(),
            role: handoff::NO_ROLE.to_string(),
            seat: None,
            pane: None,
            ended_at_ns: i64::try_from(at).unwrap(),
            harness: None,
            event_id: event.id.clone(),
            event: Some(event),
            seed_unread: false,
            seed_versions: None,
            note_only: true,
        };
        seed_store::write_ended_marker(&f.seed_base, &marker).unwrap();
        f.snap("s1", &["another item"]);
        end_session(&f, "s1");
        let note = if newer_note {
            "next: newer"
        } else {
            "next: run the gate"
        };
        assert_eq!(open_in(&f, &here), ["another item", note]);
        assert!(seed_store::ended_markers(&f.seed_base).is_empty());
    }
}

/// #45: the session's recorded root now holds another project, and claudecat knows where its own
/// moved to. The wake reads the moved one, and sends nothing for the project at the old root.
#[test]
fn binary_a_wake_after_a_move_never_reads_the_project_at_the_old_root() {
    let bin = Bin::new();
    bin.configure("https://127.0.0.1:1");
    let base = bin.root.parent().unwrap();
    let (bare, cache, old) = (base.join("bare"), base.join("claudecat"), base.join("old"));
    for dir in [&bare, &cache, &old] {
        fs::create_dir(dir).unwrap();
    }
    git_origin(&old, "other");
    let project = memory_store::project(&bin.root).unwrap();
    let other = memory_store::project(&old).unwrap();
    cort::project_candidates::record_session_project(&bin.data, "s-1", &project, &old);
    // One session of each project ended here with its database out of reach.
    for (session, root) in [("s-old", &old), ("s-own", &bin.root)] {
        let mut seed = Seed {
            items: vec![bg_item("t1", &format!("background t1: of {session}"))],
            ..Seed::default()
        };
        bin_seed(&bin, session, &mut seed);
        let ended = json!({"session_id": session, "cwd": root}).to_string();
        bin.run("hook-sleep", &ended, &[]);
        let mut marker = seed_store::read_ended_marker(&bin.data, session).unwrap();
        marker.ended_at_ns -= 10_000_000_000;
        seed_store::write_ended_marker(&bin.data, &marker).unwrap();
    }
    let mut row = vec![json!(""); 18];
    row[0] = json!(cort::measure::host_name());
    row[1] = json!("tmux");
    row[3] = json!(bin.root);
    fs::write(
        cache.join("fleet-sessions.json"),
        json!({"fetched_at": now_ns() / 1_000_000_000, "rows": [row]}).to_string(),
    )
    .unwrap();
    let db = base.join("seam.db");
    let start = json!({"session_id": "s-1", "source": "startup", "cwd": bare}).to_string();
    let out = bin.run(
        "hook-wake",
        &start,
        &[
            ("CORT_TEST_WAKE_SQLITE_DB", db.to_str().unwrap()),
            ("CLAUDECAT_DATA_DIR", cache.to_str().unwrap()),
        ],
    );
    let brief = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(brief.contains("background t1: of s-own"), "{brief}");
    assert!(!brief.contains("s-old"), "{brief}");
    let left = seed_store::ended_markers(&bin.data);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].project, other);
}

/// #46: the end hook got no further than the marker, so the note is only in the seed file, which
/// then turns 7 days old. Another session's write leaves it for the re-send; with the marker
/// expired or gone it is swept as before.
#[test]
fn binary_a_seed_file_a_live_marker_needs_outlasts_the_sweep() {
    let bin = Bin::new();
    bin.configure("https://127.0.0.1:1");
    let day = 86_400_000_000_000i64;
    let age = |session: &str| {
        fs::File::options()
            .write(true)
            .open(seed_store::seed_path(&bin.data, session))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(8 * 86_400))
            .unwrap();
    };
    for (session, ended_ago) in [("s-live", 10_000_000_000), ("s-expired", 8 * day)] {
        let mut seed = Seed {
            note: Some(sample_note(5)),
            project: Some(memory_store::project(&bin.root).unwrap()),
            ..Seed::default()
        };
        bin_seed(&bin, session, &mut seed);
        let ended = json!({"session_id": session, "cwd": bin.root}).to_string();
        bin.run("hook-sleep", &ended, &[]);
        let mut marker = seed_store::read_ended_marker(&bin.data, session).unwrap();
        marker.event = None;
        marker.ended_at_ns -= ended_ago;
        seed_store::write_ended_marker(&bin.data, &marker).unwrap();
    }
    for session in ["s-unmarked", "s-damaged", "s-unreadable"] {
        bin_seed(&bin, session, &mut Seed::default());
    }
    fs::write(seed_store::ended_path(&bin.data, "s-damaged"), "{").unwrap();
    // A directory in the marker's place gives a read error that is not "missing".
    let unreadable = seed_store::ended_path(&bin.data, "s-unreadable");
    fs::create_dir(&unreadable).unwrap();
    for session in [
        "s-live",
        "s-expired",
        "s-unmarked",
        "s-damaged",
        "s-unreadable",
    ] {
        age(session);
    }

    bin_seed(&bin, "s-writer", &mut Seed::default());
    assert!(seed_store::seed_file_exists(&bin.data, "s-live"));
    assert!(!seed_store::seed_file_exists(&bin.data, "s-expired"));
    assert!(!seed_store::seed_file_exists(&bin.data, "s-unmarked"));
    assert!(!seed_store::seed_file_exists(&bin.data, "s-damaged"));
    assert!(seed_store::seed_file_exists(&bin.data, "s-unreadable"));
    fs::remove_dir(&unreadable).unwrap();

    let db = bin.root.parent().unwrap().join("seam.db");
    let start = json!({"session_id": "s-next", "source": "startup", "cwd": bin.root}).to_string();
    let out = bin.run(
        "hook-wake",
        &start,
        &[("CORT_TEST_WAKE_SQLITE_DB", db.to_str().unwrap())],
    );
    let brief = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        brief.contains("next: run the gate (from s-live/"),
        "{brief}"
    );
    assert!(seed_store::ended_markers(&bin.data).is_empty());

    // Once the marker is gone, whatever is left there ages out like any other.
    bin_seed(&bin, "s-live", &mut Seed::default());
    age("s-live");
    bin_seed(&bin, "s-writer", &mut Seed::default());
    assert!(!seed_store::seed_file_exists(&bin.data, "s-live"));
}

/// A seed file old enough that the next sweep would take it (it has no marker).
fn age_seed_file(base: &Path, session: &str) {
    fs::File::options()
        .write(true)
        .open(seed_store::seed_path(base, session))
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(8 * 86_400))
        .unwrap();
}

/// #48: while an end holds the shared side of the seed-sweep lock, another session's write
/// cannot sweep: an 8-day-old marker-less seed file stays, and the write's own file still
/// lands. Once the guard is dropped, the next write sweeps that old file as before.
#[test]
fn while_an_end_holds_the_sweep_lock_a_write_leaves_an_old_marker_less_seed() {
    let base = tempfile::tempdir().unwrap();
    let mut old = Seed::default();
    seed_store::write_seed(base.path(), "s-old", &mut old).unwrap();
    age_seed_file(base.path(), "s-old");
    let hold = seed_store::try_sweep_shared_lock(base.path()).expect("the shared lock");
    let mut writer = Seed::default();
    seed_store::write_seed(base.path(), "s-writer", &mut writer).unwrap();
    assert!(
        seed_store::seed_file_exists(base.path(), "s-old"),
        "the held lock must stop the sweep"
    );
    assert!(
        seed_store::seed_file_exists(base.path(), "s-writer"),
        "the write's own file still lands"
    );
    drop(hold);
    let mut again = Seed::default();
    seed_store::write_seed(base.path(), "s-writer", &mut again).unwrap();
    assert!(
        !seed_store::seed_file_exists(base.path(), "s-old"),
        "the next write sweeps the old file again"
    );
}

/// #48, the issue's order: during the end's network read another session's seed write runs,
/// and an unrelated 8-day-old marker-less seed file must still exist inside that write -- the
/// end holds the shared sweep lock for its whole run. The read then fails as a timeout, and
/// the ending session's own 8-day-old seed file and its marker are both still there for the
/// next wake to hand the note over from.
struct SweepsDuringRead {
    base: PathBuf,
    old_exists: Arc<std::sync::atomic::AtomicBool>,
}

impl Transport for SweepsDuringRead {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        use std::sync::atomic::Ordering;
        let mut other = Seed::default();
        let wrote = seed_store::write_seed(&self.base, "s-other", &mut other);
        self.old_exists.store(
            wrote.is_ok() && seed_store::seed_file_exists(&self.base, "s-old"),
            Ordering::SeqCst,
        );
        let timed_out = SqliteTransport::new().unwrap();
        timed_out.fail_next_status(408);
        timed_out.post(url, body, headers)
    }
}

#[test]
fn an_end_holds_the_sweep_lock_across_its_whole_run_so_a_read_time_write_cannot_sweep() {
    let f = Fixture::new();
    // The worker's seed first, so the write that creates the old file cannot be swept by it.
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    let mut old = Seed::default();
    seed_store::write_seed(&f.seed_base, "s-old", &mut old).unwrap();
    age_seed_file(&f.seed_base, "s-old");
    age_seed_file(&f.seed_base, "s-worker");
    let old_exists = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ledger = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(SweepsDuringRead {
            base: f.seed_base.clone(),
            old_exists: old_exists.clone(),
        }),
    )
    .unwrap();
    let error = wake::run_sleep_with_seed(
        &ledger,
        f.root(),
        "s-worker",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
        false,
        &cort::handoff::Place::default(),
    )
    .expect_err("the read times out");
    assert!(
        matches!(
            error,
            memory_store::LedgerError::Remote(cort::remote::ErrorKind::Timeout)
        ),
        "{error:?}"
    );
    assert!(
        old_exists.load(std::sync::atomic::Ordering::SeqCst),
        "the old file still exists inside the read-time write"
    );
    assert!(
        f.local_seed("s-worker").is_some(),
        "its own seed file stays"
    );
    assert!(
        seed_store::read_ended_marker(&f.seed_base, "s-worker").is_some(),
        "its marker stays"
    );
    age_marker(&f, "s-worker");
    let brief = next_wake(&f, "s-next");
    assert!(brief.contains("next: run the gate"), "{brief}");
    assert_eq!(sleeps(&f).len(), 1);
    assert_eq!(open_texts(&f), NOTE_TEXTS);
    assert!(seed_store::read_ended_marker(&f.seed_base, "s-worker").is_none());
    assert!(f.local_seed("s-worker").is_none());
}

/// #48: an end that cannot take the shared side (another process holds the exclusive one)
/// still completes with its usual outcome, well inside its retry budget, and hands over
/// exactly what it always would.
#[test]
fn an_end_completes_while_the_exclusive_sweep_lock_is_held_elsewhere() {
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    let held = cort::upgrade::try_exclusive_lock(&seed_store::sweep_lock_path(&f.seed_base))
        .expect("the exclusive lock");
    let began = Instant::now();
    assert_eq!(end_session(&f, "s-worker").outcome, "slept");
    let took = began.elapsed();
    drop(held);
    assert!(took < Duration::from_secs(2), "the end took {took:?}");
    assert_eq!(open_texts(&f), NOTE_TEXTS);
}

/// The fixture's shared in-memory transport as a `Transport` a thread can build its own
/// ledger over (`Ledger` itself is not `Send`).
struct SharedInner(Arc<SqliteTransport>);

impl Transport for SharedInner {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        self.0.post(url, body, headers)
    }
}

/// Run one end on its own thread, answering its outcome within 5 s ("TIMED OUT" past that).
fn end_on_thread(f: &Fixture, session: &str) -> String {
    let inner = f.inner.clone();
    let root = f.root().to_path_buf();
    let sess = session.to_string();
    let opts = f.opts(None, None);
    let (done, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let ledger =
            Ledger::with_transport("https://example.test", "test", Box::new(SharedInner(inner)))
                .unwrap();
        let _ = done.send(
            match wake::run_sleep_with_seed(
                &ledger,
                &root,
                &sess,
                None,
                "claude-code",
                &opts,
                Instant::now(),
                false,
                &cort::handoff::Place::default(),
            ) {
                Ok(result) => result.outcome.to_string(),
                Err(error) => format!("{error:?}"),
            },
        );
    });
    rx.recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| "TIMED OUT".to_string())
}

/// #48: the shared lock is taken before the seed is read. The end starts while the test holds the
/// exclusive side; the test then rewrites the note and lets go. No ended marker may exist until
/// then, and the end must hand over the rewritten note: with the read before the lock it would
/// hand over the first one. A round counts only when all of that took under 150 ms from before
/// the end started, inside its 200 ms retry; a slower one (a loaded machine) starts over with a
/// fresh session, so load can never make it fail falsely.
#[test]
fn the_shared_lock_is_taken_before_the_seed_is_read() {
    let f = Fixture::new();
    for attempt in 0..20 {
        let session = format!("s-order-{attempt}");
        write_local_seed(&f, &session, Some(sample_note(5)), Vec::new());
        let held = cort::upgrade::try_exclusive_lock(&seed_store::sweep_lock_path(&f.seed_base))
            .expect("the exclusive lock");
        let inner = f.inner.clone();
        let root = f.root().to_path_buf();
        let opts = f.opts(None, None);
        let sess = session.clone();
        let (done, rx) = std::sync::mpsc::channel();
        let began = Instant::now();
        std::thread::spawn(move || {
            let ledger = Ledger::with_transport(
                "https://example.test",
                "test",
                Box::new(SharedInner(inner)),
            )
            .unwrap();
            let _ = done.send(
                match wake::run_sleep_with_seed(
                    &ledger,
                    &root,
                    &sess,
                    None,
                    "claude-code",
                    &opts,
                    Instant::now(),
                    false,
                    &cort::handoff::Place::default(),
                ) {
                    Ok(result) => result.outcome.to_string(),
                    Err(error) => format!("{error:?}"),
                },
            );
        });
        while began.elapsed() < Duration::from_millis(60) {
            std::thread::sleep(Duration::from_millis(2));
        }
        let marker_seen = seed_store::read_ended_marker(&f.seed_base, &session).is_some();
        let rewritten = Note {
            next: Some("the rewritten note".into()),
            ..sample_note(6)
        };
        write_local_seed(&f, &session, Some(rewritten), Vec::new());
        drop(held);
        let counts = began.elapsed() < Duration::from_millis(150);
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the end finished");
        if !counts {
            continue;
        }
        assert!(!marker_seen, "a marker was written without the lock");
        assert!(
            open_texts(&f).contains(&"next: the rewritten note".to_string()),
            "the seed was read before the lock was taken: {:?}",
            open_texts(&f)
        );
        return;
    }
    panic!("no round finished in time in 20 attempts");
}

/// #48, the production entry: while `cort hook-sleep` waits on its database read it holds the
/// shared lock, so the test's own exclusive try is refused. Dropping the connection lets the
/// hook finish. Every wait is bounded, and a round so slow that the hook may already have given up
/// at its own 4 s deadline does not count.
#[test]
fn the_binary_holds_the_shared_lock_while_its_database_read_waits() {
    assert!(
        (0..5).any(|_| the_binary_refused_a_sweep_in_time()),
        "no round finished in time in 5 attempts"
    );
}

fn the_binary_refused_a_sweep_in_time() -> bool {
    let bin = std::sync::Arc::new(Bin::new());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    // https, as the recall tests' silent server: the connect is what the test needs, not the
    // handshake -- it never completes against a raw listener.
    bin.configure(&format!("https://{}", listener.local_addr().unwrap()));
    let mut seed = Seed {
        project: Some(memory_store::project(&bin.root).unwrap()),
        ..Seed::default()
    };
    bin_seed(&bin, "s-hold", &mut seed);
    let payload = json!({
        "hook_event_name": "SessionEnd", "session_id": "s-hold", "cwd": bin.root,
    })
    .to_string();
    let (done, rx) = std::sync::mpsc::channel();
    let runner = std::sync::Arc::clone(&bin);
    let began = Instant::now();
    std::thread::spawn(move || {
        let _ = done.send(runner.run("hook-sleep", &payload, &[]));
    });
    listener.set_nonblocking(true).unwrap();
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if began.elapsed() >= Duration::from_secs(10) {
                    if let Ok(out) = rx.recv_timeout(Duration::from_secs(1)) {
                        panic!(
                            "no connection arrived; the hook exited {} with stdout {:?}, stderr \
                             {:?} and rows {:?}",
                            out.status,
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr),
                            bin.rows("hook-sleep")
                        );
                    }
                    panic!("no connection arrived and the hook did not exit");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{error}"),
        }
    };
    let tried = cort::upgrade::try_exclusive_lock(&seed_store::sweep_lock_path(&bin.data));
    let in_time = began.elapsed() < Duration::from_secs(3);
    if in_time {
        assert!(
            matches!(tried, Err(cort::upgrade::LockError::AdmissionBusy)),
            "the hook must hold the shared lock, got {tried:?}"
        );
    }
    drop(tried);
    drop(stream);
    drop(listener);
    let out = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("the hook finished");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "{}");
    in_time
}

/// #48: an end that settles without the database (here: none configured) still sweeps, after it
/// has let its hold go, so a machine where only hook-sleep writes seeds keeps sweeping. Its own
/// old file, note included, is not swept.
#[test]
fn an_unconfigured_end_still_sweeps_through_its_own_settle_write() {
    let bin = Bin::new();
    let mut old = Seed::default();
    bin_seed(&bin, "s-old", &mut old);
    let mut own = Seed {
        note: Some(sample_note(5)),
        ..Seed::default()
    };
    bin_seed(&bin, "s-own", &mut own);
    age_seed_file(&bin.data, "s-old");
    age_seed_file(&bin.data, "s-own");
    let payload = json!({
        "hook_event_name": "SessionEnd", "session_id": "s-own", "cwd": bin.root,
    })
    .to_string();
    let out = bin.run("hook-sleep", &payload, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(last_row(&bin, "hook-sleep")["hook"], "not_configured");
    let (kept, _) = seed_store::read_seed(&bin.data, "s-own").expect("its own seed stays");
    assert_eq!(kept.note, Some(sample_note(5)));
    assert!(
        !seed_store::seed_file_exists(&bin.data, "s-old"),
        "the end sweeps after it settled"
    );
}

/// #48: a symlink in the lock file's place means "no lock": the end and the write both
/// succeed, and the target keeps its mode and its bytes.
#[test]
fn a_symlink_in_the_sweep_locks_place_touches_nothing_and_blocks_no_one() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    let target = f.seed_base.join("sweep-target");
    fs::write(&target, b"target bytes").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    // The write above created the lock file as a regular file; replace it with the symlink.
    fs::remove_file(seed_store::sweep_lock_path(&f.seed_base)).unwrap();
    symlink(&target, seed_store::sweep_lock_path(&f.seed_base)).unwrap();
    assert_eq!(end_on_thread(&f, "s-worker"), "slept");
    let mut writer = Seed::default();
    seed_store::write_seed(&f.seed_base, "s-writer", &mut writer).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"target bytes".to_vec());
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o755,
        "the symlink's target keeps its mode"
    );
}

/// #48: a FIFO in the lock file's place means "no lock" too: neither an end nor a write
/// waits on it.
#[test]
fn a_fifo_in_the_sweep_locks_place_blocks_neither_end_nor_write() {
    let f = Fixture::new();
    write_local_seed(&f, "s-worker", Some(sample_note(5)), Vec::new());
    let fifo = seed_store::sweep_lock_path(&f.seed_base);
    // The write above created the lock file as a regular file; replace it with the FIFO.
    fs::remove_file(&fifo).unwrap();
    let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    assert_eq!(
        end_on_thread(&f, "s-worker"),
        "slept",
        "the end must not wait on the FIFO"
    );
    let (done, rx) = std::sync::mpsc::channel();
    let base = f.seed_base.clone();
    std::thread::spawn(move || {
        let mut writer = Seed::default();
        let _ = done.send(seed_store::write_seed(&base, "s-writer", &mut writer));
    });
    assert!(
        rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the write must not wait on the FIFO"
    );
}

/// #48: the first write in a fresh data directory creates the lock file 0600.
#[test]
fn the_sweep_lock_file_is_created_0600() {
    use std::os::unix::fs::PermissionsExt;
    let base = tempfile::tempdir().unwrap();
    let mut seed = Seed::default();
    seed_store::write_seed(base.path(), "s-writer", &mut seed).unwrap();
    let mode = fs::metadata(seed_store::sweep_lock_path(base.path()))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}
