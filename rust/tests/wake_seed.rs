//! Tests for the wake seed's storage and hooks (i19-t3): the local seed file, the `seed`
//! handoff event and its fold, and the `hook-snap` / `hook-sleep` thread layout, against the
//! in-memory Hrana remote like `wake.rs`. Transcript fixtures are the minimal redacted shapes
//! of ticket i19-t2 (full shapes live in `snap_seed.rs`).

use cort::handoff::{self, EventKind, HandoffEvent};
use cort::memory_store::{self, Ledger};
use cort::remote::{SqliteTransport, Transport};
use cort::role_store::{self, Identity};
use cort::seed_store;
use cort::snap_seed::{ItemKind, Seed, SeedItem, MAX_SEED_BYTES};
use cort::wake::{self, SeedOpts, Source};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    }
}

fn bg_item(id: &str, text: &str) -> SeedItem {
    seed_item(ItemKind::Background, id, text)
}

/// A `seed` event body as the database stores it, parsed the way a reader parses it.
fn seed_event(id: &str, role: &str, session: &str, at: i128, items: &[SeedItem]) -> HandoffEvent {
    let mut seed = Seed {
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
    // Never an adoptable item, never a snap item, never `ended_without_sleep`.
    assert!(folded.items.is_empty());
    assert!(handoff::continuation(&folded, "s1").is_none());
    let (adoption, in_flight) = wake::filtered_adoption(&folded, "dev", "s2", None);
    assert!(adoption.items.is_empty() && adoption.ended_without_sleep.is_none());
    assert!(in_flight.is_none());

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

    // A seed beside a snap never enters the snap's items and never sets the crash reading.
    let snap = snap_event("5555000000000005", "dev", "s1", 500, &["real work"]);
    let folded = handoff::fold(vec![s2, snap.clone()], 1_000);
    let cont = handoff::continuation(&folded, "s1").expect("continuation");
    assert_eq!(cont.items.len(), 1);
    assert_eq!(cont.items[0].text, "real work");
    let (adoption, _) = wake::filtered_adoption(&folded, "dev", "s2", None);
    // The crash reading comes from the snap alone: adding the seed changes it not at all.
    let (snap_only, _) =
        wake::filtered_adoption(&handoff::fold(vec![snap.clone()], 1_000), "dev", "s2", None);
    assert_eq!(adoption.ended_without_sleep, snap_only.ended_without_sleep);
    assert_eq!(adoption.ended_without_sleep.as_deref(), Some("500"));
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

// ---------------------------------------------------------------------------------------------
// Local seed file (§3.1) and the transcript window (§3.3)
// ---------------------------------------------------------------------------------------------

#[test]
fn seed_file_modes_symlink_refusal_and_round_trip() {
    let base = tempfile::tempdir().unwrap();
    let mut seed = Seed {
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
    let old_seed = dir.join("0".repeat(64) + ".json");
    fs::write(&old_seed, "{}").unwrap();
    #[cfg(unix)]
    {
        // Eight days ago: past the 7-day cleanup.
        let eight_days_ago = (now_ns() / 1_000_000_000 - 8 * 86_400) as i64;
        let status = Command::new("touch")
            .args(["-d", &format!("@{eight_days_ago}")])
            .arg(&old_seed)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let fresh_seed = dir.join("1".repeat(64) + ".json");
    fs::write(&fresh_seed, "{}").unwrap();

    // The 64 KiB cap drops the oldest items first and counts them.
    let mut seed = Seed {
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

    // The write removed the leftovers and the old seed file, kept the fresh other seed.
    assert!(!dir.join(".tmp.4242.7.tmp").exists());
    assert!(!dir.join("stale.tmp").exists());
    #[cfg(unix)]
    assert!(
        !old_seed.exists(),
        "a seed file older than 7 days is removed"
    );
    assert!(fresh_seed.exists());
}

#[test]
fn remove_if_unchanged_keeps_a_newer_file() {
    let base = tempfile::tempdir().unwrap();
    let mut seed = Seed {
        items: vec![bg_item("t1", "background t1: one")],
    };
    seed_store::write_seed(base.path(), "s1", &mut seed).unwrap();
    let (_, bytes) = seed_store::read_seed(base.path(), "s1").unwrap();
    // A later write lands before the removal is attempted.
    let mut newer = Seed {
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
        role_store::who_with(temp.path(), &ledger).unwrap();
        let host = Identity::new(Some("probe"), None, Some("a")).unwrap().host;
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

    fn events(&self) -> Vec<HandoffEvent> {
        cort::handoff_store::read_events_with(
            &self.ledger,
            &memory_store::project(self.root()).unwrap(),
        )
        .unwrap()
    }

    fn assign_here(&self, role: &str) {
        let identity = Identity::new(Some("human"), None, Some("a")).unwrap();
        role_store::assign_with(
            self.root(),
            role,
            &self.host,
            &identity,
            Some("human"),
            None,
            &self.ledger,
        )
        .unwrap();
    }

    /// Claim `role` for `session` through a startup wake (the way a real session does).
    fn claim(&self, role: &str, session: &str) {
        self.assign_here(role);
        wake::run_with(
            &self.ledger,
            self.root(),
            session,
            Source::Startup,
            Some("glm-5.3"),
            None,
            None,
        );
    }

    fn snap(&self, role: &str, session: &str, texts: &[&str]) {
        cort::handoff_store::snap_with(
            self.root(),
            cort::handoff_store::SnapArgs {
                role: role.into(),
                session: session.into(),
                items: texts
                    .iter()
                    .map(|t| cort::handoff::HandoffItem {
                        text: t.to_string(),
                        probe: None,
                        until: None,
                        status: None,
                        why: None,
                    })
                    .collect(),
                harness: None,
            },
            &self.ledger,
        )
        .unwrap();
    }

    fn opts(&self, transcript: Option<PathBuf>, trigger: Option<&str>) -> SeedOpts {
        SeedOpts {
            transcript_path: transcript.map(|p| p.to_string_lossy().into_owned()),
            trigger: trigger.map(str::to_string),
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
    f.claim("dev", "s1");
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
    f.claim("dev", "s1");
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
fn hook_snap_role_less_writes_no_event_but_writes_local_file() {
    let f = Fixture::new();
    let transcript = f.write_transcript("t.jsonl", &bg_pair("u1", "task1", "worker job"));
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s-none",
        "claude-code",
        &f.opts(Some(transcript), Some("manual")),
        Instant::now(),
    )
    .unwrap();
    assert_eq!(res.outcome, "no_role");
    assert!(
        f.events().is_empty(),
        "a role-less session writes nothing to the db"
    );
    let local = f.local_seed("s-none").expect("local seed only");
    assert_eq!(local.items.len(), 1);
    assert!(local.items[0].text.contains("worker job"));
}

#[test]
fn hook_snap_empty_seed_is_written_to_clear_a_previous_one() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    let mut prev = Seed {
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
    f.claim("dev", "s1");
    let res = wake::run_snap_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        "claude-code",
        &f.opts(None, Some("manual")),
        Instant::now(),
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
    f.claim("dev", "s1");
    let mut prev = Seed {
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
// hook-sleep hand-over (§6, §13.8-13.9)
// ---------------------------------------------------------------------------------------------

#[test]
fn hook_sleep_hands_over_seed_items_deduped_by_text_beside_snap_items() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.snap("dev", "s1", &["background t1: shared", "snap only"]);
    // The snap item that equals a seed item keeps its probe: give the shared one a probe by
    // rewriting the snap through the store with one.
    let mut prev = Seed {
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
    // The local file was removed (bytes unchanged).
    assert!(f.local_seed("s1").is_none());
    // The lease was released in the same pipeline.
    assert!(
        role_store::who_with(f.root(), &f.ledger).unwrap()["holders"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn hook_sleep_caps_at_max_items_snap_first_and_counts_the_left_out() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.snap("dev", "s1", &["snap one", "snap two"]);
    let mut prev = Seed {
        items: (0..25)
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
    assert_eq!(items.len(), handoff::MAX_ITEMS);
    assert_eq!(items[0].text, "snap one");
    assert_eq!(items[1].text, "snap two");
    assert_eq!(sleeps[0].why.as_deref(), Some("7 items left out: cap 20"));
}

#[test]
fn hook_sleep_seed_goes_only_to_roles_still_held() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    // A snap on a role this session does not hold (lost or never taken).
    f.snap("ops", "s1", &["ops snap work"]);
    let mut prev = Seed {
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
    )
    .unwrap();
    assert_eq!(res.outcome, "slept");
    let mut sleeps: Vec<_> = f
        .events()
        .into_iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .collect();
    sleeps.sort_by(|a, b| a.role.cmp(&b.role));
    assert_eq!(sleeps.len(), 2, "{sleeps:?}");
    let dev: Vec<&str> = sleeps[0]
        .items
        .as_ref()
        .unwrap()
        .iter()
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(
        dev,
        ["background t1: seeded"],
        "seed items reach the held role"
    );
    let ops: Vec<&str> = sleeps[1]
        .items
        .as_ref()
        .unwrap()
        .iter()
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(ops, ["ops snap work"], "the unheld role gets no seed items");
}

#[test]
fn hook_sleep_never_writes_the_local_file_and_removes_it_on_noop_too() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    // A local file whose carried item the window keeps, plus a new start: the computed seed
    // differs from the bytes read, so if the thread wrote the file it would survive the
    // compare-before-remove -- it must not write (§13.8).
    let mut prev = Seed {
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

    // A role-less session with a local file: noop, and the file is still removed (§13.8).
    let mut prev = Seed {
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
    )
    .unwrap();
    assert_eq!(res.outcome, "noop");
    assert!(f.local_seed("s-none").is_none(), "removed on every path");
}

#[test]
fn hook_sleep_without_seed_keeps_the_existing_sleep_and_release() {
    let f = Fixture::new();
    f.claim("dev", "s1");
    let res = wake::run_sleep_with_seed(
        &f.ledger,
        f.root(),
        "s1",
        None,
        "claude-code",
        &f.opts(None, None),
        Instant::now(),
    )
    .unwrap();
    assert_eq!(res.outcome, "released");
    assert!(f
        .events()
        .iter()
        .find(|e| e.kind == EventKind::Sleep)
        .is_none());
    assert!(
        role_store::who_with(f.root(), &f.ledger).unwrap()["holders"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

// ---------------------------------------------------------------------------------------------
// alias_remove covers seed rows
// ---------------------------------------------------------------------------------------------

#[test]
fn alias_remove_refuses_to_separate_a_sessions_seed_from_its_snap() {
    use cort::memory_store::{alias_add_with, alias_remove_with, AliasFrom};
    let old = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let f = Fixture::new();
    f.claim("dev", "s1");
    f.snap("dev", "s1", &["A"]);
    let mut prev = Seed {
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
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "{}");
    let rows = bin.rows("hook-snap");
    assert_eq!(rows[0]["hook"], "not_configured");
    assert_eq!(rows[0]["seed_read_gave_up"], 1, "{rows:?}");
    assert_eq!(rows[0]["trigger"], "manual");
    assert_eq!(rows[0]["seeded"], 0, "the read gave up before any line");
    let local = seed_store::read_seed(&bin.data, "s-bin").expect("the joined thread wrote it");
    assert!(local.0.items.is_empty());

    // Without the override the same payload seeds one item and counts it.
    let out = bin.run("hook-snap", &payload, &[]);
    assert_eq!(out.status.code(), Some(0));
    let rows = bin.rows("hook-snap");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["seeded"], 1, "{rows:?}");
    assert_eq!(rows[1]["seed_no_transcript"], 0);
    assert!(
        !rows[1].to_string().contains("background job"),
        "counts only, never text"
    );
    let local = seed_store::read_seed(&bin.data, "s-bin").expect("local seed");
    assert_eq!(local.0.items.len(), 1);

    // hook-sleep on the same unconfigured machine still removes the local file (§13.8).
    let payload = json!({
        "hook_event_name": "SessionEnd", "session_id": "s-bin",
        "transcript_path": transcript, "cwd": bin.root,
    })
    .to_string();
    let out = bin.run("hook-sleep", &payload, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        seed_store::read_seed(&bin.data, "s-bin").is_none(),
        "removed on every path"
    );
}
