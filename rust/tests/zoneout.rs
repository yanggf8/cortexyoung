//! `cort zoneout` (#21 §2.1): the verb's refusals, write cases, database events and
//! output shapes, against the real binary. The database is the wake tests' file-backed
//! sqlite seam (`CORT_TEST_WAKE_SQLITE_DB`); `run` also covers the absent database.

use cort::memory_store::{self, Ledger};
use cort::remote::SqliteTransport;
use cort::seed_store;
use cort::snap_seed::{ItemKind, Note, Seed, SeedItem};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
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

fn bg_item(id: &str, text: &str) -> SeedItem {
    SeedItem {
        kind: ItemKind::Background,
        id: id.into(),
        text: text.into(),
        fire_at_ns: None,
        output_path: Some("/tmp/out.txt".into()),
        zoneout_output_bytes: Some(12),
        zoneout_output_mtime_ns: Some(34),
    }
}

struct Bin {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    db_path: PathBuf,
}

impl Bin {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("cort-zoneout-")
            .tempdir()
            .unwrap();
        let root = temp.path().canonicalize().unwrap().join("repo");
        fs::create_dir(&root).unwrap();
        git_origin(&root, "zoneout-bin");
        Bin {
            data: root.parent().unwrap().join("data"),
            cache: root.parent().unwrap().join("cache"),
            db_path: root.parent().unwrap().join("wake.db"),
            root,
            _temp: temp,
        }
    }

    fn configure(&self) {
        fs::create_dir_all(&self.data).unwrap();
        fs::write(
            self.data.join("turso-memory.json"),
            json!({"url": "https://example.test", "token": "test"}).to_string(),
        )
        .unwrap();
    }

    /// A ledger over the same file the binary reaches through the sqlite seam, with the
    /// tables provisioned once (any read creates them).
    fn ledger(&self) -> Ledger {
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(SqliteTransport::open(&self.db_path).unwrap()),
        )
        .unwrap();
        cort::handoff_store::list_with(&self.root, None, true, &ledger).unwrap();
        ledger
    }

    fn run(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cort"));
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.parent().unwrap())
            .env("CORT_MEMORY_DIR", &self.data)
            .env("CORT_CACHE_DIR", &self.cache)
            .env("CORT_MACHINE_ID", "zoneout-test")
            .env("CORT_TEST_WAKE_SQLITE_DB", &self.db_path)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in envs {
            command.env(key, value);
        }
        command.output().unwrap()
    }

    fn rows(&self) -> Vec<Value> {
        let db = rusqlite::Connection::open(self.cache.join("usage.db")).unwrap();
        let mut stmt = db
            .prepare(
                "SELECT args_summary FROM command_log WHERE command = 'zoneout' ORDER BY rowid",
            )
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
            .collect()
    }

    fn local(&self, session: &str) -> Option<Seed> {
        seed_store::read_seed(&self.data, session).map(|(seed, _)| seed)
    }

    fn write_local(&self, session: &str, seed: &mut Seed) {
        seed_store::write_seed(&self.data, session, seed).unwrap();
    }

    fn sql_bodies(&self, table: &str) -> Vec<Value> {
        let db = rusqlite::Connection::open(&self.db_path).unwrap();
        let mut stmt = db
            .prepare(&format!("SELECT body FROM {table} ORDER BY rowid"))
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|b| serde_json::from_str(&b.unwrap()).unwrap())
            .collect()
    }

    fn seed_events(&self) -> Vec<Value> {
        self.sql_bodies("project_handoffs")
            .into_iter()
            .filter(|body| body["kind"] == "seed")
            .collect()
    }

    fn insert(&self, table: &str, body: Value) {
        let project = memory_store::project(&self.root).unwrap();
        let db = rusqlite::Connection::open(&self.db_path).unwrap();
        db.execute(
            &format!("INSERT INTO {table} VALUES (?1, ?2, ?3)"),
            rusqlite::params![
                project,
                format!("{:016x}", NEXT_ID.fetch_add(1, Ordering::Relaxed)),
                body.to_string()
            ],
        )
        .unwrap();
    }

    /// A live claim of `role` by `session`, as a raw role event (the fold needs no more).
    fn claim(&self, role: &str, session: &str) {
        self.insert(
            "project_roles",
            json!({
                "id": format!("c{:015x}", NEXT_ID.fetch_add(1, Ordering::Relaxed)),
                "kind": "claim", "role": role, "session": session, "host": "this-host",
                "model": "test-model", "account": "test-account",
                "recorded_at": now_ns().to_string(),
            }),
        );
    }

    /// A `seed` event body as the database stores it, with db-form items.
    fn insert_db_seed(&self, role: &str, session: &str, items: &[SeedItem], note: Option<&Note>) {
        let db_items: Vec<Value> = items
            .iter()
            .map(|item| json!({"kind": item.kind, "id": item.id, "text": item.text}))
            .collect();
        let mut body = json!({
            "id": format!("5{:015x}", NEXT_ID.fetch_add(1, Ordering::Relaxed)),
            "kind": "seed", "role": role, "session": session,
            "items": db_items, "recorded_at": now_ns().to_string(),
        });
        if let Some(note) = note {
            body["note"] = serde_json::to_value(note).unwrap();
        }
        self.insert("project_handoffs", body);
    }
}

fn payload(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout is not JSON (exit {:?}): {} / {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn old_note() -> Note {
    Note {
        doing: Some("old doing".into()),
        next: None,
        promised: Vec::new(),
        waiting: Vec::new(),
        written_at_ns: 111,
    }
}

fn local_seed(items: Vec<SeedItem>, note: Option<Note>) -> Seed {
    Seed {
        ended: Vec::new(),
        items,
        note,
        zoned_out_at_ns: Some(123),
        transcript_path: Some("/tmp/t.jsonl".into()),
        note_cleared_at_ns: Some(999),
        project: None,
    }
}

#[test]
fn clear_with_a_field_and_no_field_no_clear_are_refused() {
    let bin = Bin::new();
    let out = bin.run(
        &["zoneout", "--session", "s1", "--clear", "--doing", "x"],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    let value = payload(&out);
    assert_eq!(value["error"], "zoneout_clear_with_fields", "{value}");
    assert!(value["detail"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f.as_str() == Some("--doing")));

    let out = bin.run(&["zoneout", "--session", "s1"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(payload(&out)["error"], "zoneout_empty");

    assert!(bin.local("s1").is_none(), "a refusal writes nothing");
    let rows = bin.rows();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["fields_set"], 0, "a refusal writes no text");
    assert_eq!(rows[0]["cleared"], 1);
    assert_eq!(rows[1]["fields_set"], 0);
    assert_eq!(rows[1]["cleared"], 0);
}

#[test]
fn blank_control_characters_and_line_separators_are_refused() {
    let bin = Bin::new();
    for (text, code) in [
        ("   ", "zoneout_text_empty"),
        ("a\tb", "zoneout_control_chars"),
        ("a\u{2028}b", "zoneout_line_separator"),
        ("a\u{2029}b", "zoneout_line_separator"),
    ] {
        let out = bin.run(&["zoneout", "--session", "s1", "--doing", text], &[]);
        assert_eq!(out.status.code(), Some(1), "{text:?}");
        let value = payload(&out);
        assert_eq!(value["error"], code, "{text:?}: {value}");
        assert_eq!(value["detail"]["fields"], json!(["--doing"]));
    }
    assert!(bin.local("s1").is_none());
}

#[test]
fn the_280_byte_bound_counts_bytes_per_text() {
    let bin = Bin::new();
    // 94 three-byte characters are 282 bytes: over the bound though under 280 characters.
    let too_long = "界".repeat(94);
    assert_eq!(too_long.len(), 282);
    let out = bin.run(&["zoneout", "--session", "s1", "--doing", &too_long], &[]);
    assert_eq!(out.status.code(), Some(1));
    let value = payload(&out);
    assert_eq!(value["error"], "zoneout_text_too_long", "{value}");
    assert_eq!(value["detail"]["fields"], json!(["--doing"]));
    assert!(bin.local("s1").is_none());

    // 93 characters are 279 bytes and pass; a second 271-byte text beside them also
    // passes, because the bound is per text, never a total.
    let fits = "界".repeat(93);
    let other = "x".repeat(271);
    let out = bin.run(
        &[
            "zoneout",
            "--session",
            "s1",
            "--doing",
            &fits,
            "--next",
            &other,
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let local = bin.local("s1").expect("written");
    assert_eq!(local.note.unwrap().next.unwrap().len(), 271);
}

#[test]
fn more_than_eight_texts_is_refused() {
    let bin = Bin::new();
    let texts: Vec<String> = (0..9).map(|i| format!("promise {i}")).collect();
    let mut args: Vec<&str> = vec!["zoneout", "--session", "s1"];
    for text in &texts {
        args.push("--promised");
        args.push(text);
    }
    let out = bin.run(&args, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(payload(&out)["error"], "zoneout_too_many_texts");
    assert!(bin.local("s1").is_none());
}

#[test]
fn a_secret_refuses_the_whole_call_names_every_field_and_records_the_row() {
    let bin = Bin::new();
    let secret_a = format!("ghp_{}", "a".repeat(20));
    let secret_b = format!("sk-{}", "b".repeat(20));
    let out = bin.run(
        &[
            "zoneout",
            "--session",
            "s1",
            "--doing",
            &format!("working on {secret_a}"),
            "--promised",
            "a fine promise",
            "--promised",
            &format!("also {secret_b}"),
            "--waiting",
            "the review",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    let value = payload(&out);
    assert_eq!(value["error"], "zoneout_secret_refused", "{value}");
    assert_eq!(
        value["detail"]["fields"],
        json!(["--doing", "--promised #2"]),
        "{value}"
    );
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !shown.contains(&secret_a) && !shown.contains(&secret_b),
        "{shown}"
    );
    assert!(bin.local("s1").is_none(), "nothing was written");
    let rows = bin.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["verb"], "zoneout");
    assert_eq!(rows[0]["fields_set"], 0, "a refusal writes no text");
    assert_eq!(rows[0]["refused_secret"], 2);
    assert_eq!(rows[0]["cleared"], 0);
    assert_eq!(rows[0]["db_written"], 0);
}

#[test]
fn the_secret_screen_runs_before_the_clear_with_fields_refusal() {
    // `--clear` with a field is refused either way, but the secret screen runs first: the
    // refusal names the secret field and the row counts it.
    let bin = Bin::new();
    let secret = format!("ghp_{}", "c".repeat(20));
    let out = bin.run(
        &[
            "zoneout",
            "--session",
            "s1",
            "--clear",
            "--doing",
            &format!("x {secret}"),
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(shown.contains("zoneout_secret_refused"), "{shown}");
    assert!(!shown.contains(&secret), "{shown}");
    assert!(bin.local("s1").is_none(), "nothing was written");
    let rows = bin.rows();
    assert_eq!(rows[0]["refused_secret"], 1);
    assert_eq!(rows[0]["fields_set"], 0);
}

#[test]
fn without_a_database_the_local_file_is_written_and_lean_says_db_none() {
    let bin = Bin::new();
    let out = bin.run(
        &[
            "zoneout",
            "--session",
            "s1",
            "--doing",
            "building",
            "--next",
            "test it",
            "--promised",
            "report by five",
            "--promised",
            "ship it",
            "--waiting",
            "the review",
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value = payload(&out);
    assert_eq!(value["session"], "s1");
    assert_eq!(value["cleared"], false);
    assert_eq!(value["local_written"], true);
    assert_eq!(value["db_written"], 0);
    assert!(value["db_error"].is_null(), "{value}");
    let note = &value["note"];
    assert_eq!(note["doing"], "building");
    assert_eq!(note["next"], "test it");
    assert_eq!(note["promised"], json!(["report by five", "ship it"]));
    assert_eq!(note["waiting"], json!(["the review"]));
    assert!(note["written_at_ns"].as_i64().unwrap() > 0);

    let local = bin.local("s1").expect("local seed");
    assert!(local.items.is_empty());
    assert_eq!(
        local.note.as_ref().unwrap().doing.as_deref(),
        Some("building")
    );

    let out = bin.run(
        &["zoneout", "--session", "s1", "--doing", "x", "-f", "lean"],
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "zoneout: 1 texts; local written; db none\n"
    );
    let rows = bin.rows();
    assert_eq!(rows[0]["fields_set"], 5);
    assert_eq!(rows[0]["db_written"], 0);
}

#[test]
fn an_existing_local_file_keeps_items_and_capture_fields_and_a_new_note_clears_the_clear_stamp() {
    let bin = Bin::new();
    bin.write_local(
        "s1",
        &mut local_seed(vec![bg_item("t1", "background t1: work")], Some(old_note())),
    );
    let out = bin.run(&["zoneout", "--session", "s1", "--doing", "new doing"], &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let local = bin.local("s1").unwrap();
    assert_eq!(local.items.len(), 1);
    assert_eq!(local.items[0].text, "background t1: work");
    assert_eq!(local.items[0].output_path.as_deref(), Some("/tmp/out.txt"));
    assert_eq!(local.zoned_out_at_ns, Some(123));
    assert_eq!(local.transcript_path.as_deref(), Some("/tmp/t.jsonl"));
    assert_eq!(local.note.unwrap().doing.as_deref(), Some("new doing"));
    assert_eq!(
        local.note_cleared_at_ns, None,
        "a new note removes the clear stamp"
    );
}

#[test]
fn clear_removes_the_note_sets_the_stamp_and_leans_cleared() {
    let bin = Bin::new();
    bin.write_local(
        "s1",
        &mut local_seed(vec![bg_item("t1", "background t1: work")], Some(old_note())),
    );
    let out = bin.run(
        &["zoneout", "--session", "s1", "--clear", "-f", "lean"],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "zoneout: cleared; local written; db none\n"
    );
    let local = bin.local("s1").unwrap();
    assert!(local.note.is_none());
    assert!(local.note_cleared_at_ns.is_some_and(|at| at > 999));
    assert_eq!(local.items.len(), 1, "items are kept");

    let out = bin.run(&["zoneout", "--session", "s1", "--clear"], &[]);
    let value = payload(&out);
    assert!(value["note"].is_null());
    assert_eq!(value["cleared"], true);
    let rows = bin.rows();
    assert_eq!(rows[0]["cleared"], 1);
    assert_eq!(rows[0]["fields_set"], 0);
}

#[test]
fn an_existing_local_file_writes_the_sessions_one_seed_event() {
    let bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.claim("role-b", "s1");
    bin.claim("role-a", "s1");
    bin.write_local(
        "s1",
        &mut local_seed(vec![bg_item("t1", "background t1: work")], Some(old_note())),
    );
    let out = bin.run(&["zoneout", "--session", "s1", "--doing", "new doing"], &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value = payload(&out);
    assert_eq!(value["db_written"], 1);
    assert!(value["db_error"].is_null());

    let events = bin.seed_events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["role"], "(none)");
    assert_eq!(events[0]["session"], "s1");
    assert_eq!(events[0]["items"][0]["text"], "background t1: work");
    assert_eq!(events[0]["items"][0]["id"], "t1");
    assert_eq!(events[0]["note"]["doing"], "new doing");
    assert!(
        events[0]["items"][0].get("output_path").is_none(),
        "no path leaves the machine"
    );

    let out = bin.run(
        &[
            "zoneout",
            "--session",
            "s1",
            "--doing",
            "again",
            "-f",
            "lean",
        ],
        &[],
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "zoneout: 1 texts; local written; db 1 event\n"
    );
    assert_eq!(bin.rows()[0]["db_written"], 1);
}
#[test]
fn with_no_local_file_the_database_seed_items_are_read_first() {
    let bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.claim("role-a", "s1");
    let db_note = old_note();
    bin.insert_db_seed(
        "role-a",
        "s1",
        &[bg_item("db1", "background db1: from the database")],
        Some(&db_note),
    );
    let out = bin.run(&["zoneout", "--session", "s1", "--next", "next step"], &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value = payload(&out);
    assert_eq!(value["db_written"], 1);

    let local = bin
        .local("s1")
        .expect("local seed written from the db items");
    assert_eq!(local.items.len(), 1);
    assert_eq!(local.items[0].id, "db1");
    assert_eq!(local.items[0].text, "background db1: from the database");
    assert_eq!(local.note.unwrap().next.as_deref(), Some("next step"));

    let events = bin.seed_events();
    assert_eq!(
        events.len(),
        2,
        "the seeded one and the zoneout one: {events:?}"
    );
    let written = &events[1];
    assert_eq!(written["items"][0]["id"], "db1");
    assert_eq!(written["note"]["next"], "next step");
}
#[test]
fn with_no_local_file_no_db_seed_and_no_role_the_seed_event_writes_as_none() {
    let bin = Bin::new();
    bin.configure();
    bin.ledger();
    let out = bin.run(&["zoneout", "--session", "s1", "--doing", "x"], &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value = payload(&out);
    assert_eq!(value["db_written"], 1);
    assert!(bin.local("s1").unwrap().items.is_empty());
    let events = bin.seed_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["role"], "(none)");

    let out = bin.run(
        &["zoneout", "--session", "s1", "--doing", "y", "-f", "lean"],
        &[],
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "zoneout: 1 texts; local written; db 1 event\n"
    );
}
#[test]
fn with_no_local_file_a_failed_database_read_refuses_and_writes_nothing() {
    let bin = Bin::new();
    bin.configure();
    // The seam points at a directory: the transport cannot open it, so the read fails.
    let dir = bin.root.parent().unwrap().join("not-a-db-dir");
    fs::create_dir(&dir).unwrap();
    let out = bin.run(
        &["zoneout", "--session", "s1", "--doing", "x"],
        &[("CORT_TEST_WAKE_SQLITE_DB", dir.to_str().unwrap())],
    );
    assert_eq!(out.status.code(), Some(1));
    let value = payload(&out);
    assert_eq!(value["error"], "zoneout_db_read_failed", "{value}");
    assert!(value["detail"]["message"]
        .as_str()
        .unwrap()
        .contains("retry"));
    assert!(
        bin.local("s1").is_none(),
        "writing items: [] would shadow the db seed"
    );
    assert_eq!(bin.rows().len(), 1);
}

#[test]
fn with_a_local_file_a_failed_database_read_fills_db_error_and_still_exits_zero() {
    let bin = Bin::new();
    bin.configure();
    bin.write_local("s1", &mut local_seed(Vec::new(), Some(old_note())));
    let dir = bin.root.parent().unwrap().join("not-a-db-dir");
    fs::create_dir(&dir).unwrap();
    let envs = [("CORT_TEST_WAKE_SQLITE_DB", dir.to_str().unwrap())];
    let out = bin.run(&["zoneout", "--session", "s1", "--clear"], &envs);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value = payload(&out);
    assert!(
        value["db_error"].as_str().is_some_and(|s| !s.is_empty()),
        "{value}"
    );
    assert_eq!(value["db_written"], 0);
    let local = bin.local("s1").unwrap();
    assert!(local.note.is_none());
    assert!(local.note_cleared_at_ns.is_some());

    let out = bin.run(
        &["zoneout", "--session", "s1", "--doing", "x", "-f", "lean"],
        &envs,
    );
    assert_eq!(out.status.code(), Some(0));
    let lean = String::from_utf8_lossy(&out.stdout);
    assert!(
        lean.starts_with("zoneout: 1 texts; local written; db unavailable: "),
        "{lean}"
    );
    assert!(!lean.contains("db error:"), "{lean}");
}

#[test]
fn a_config_error_counts_as_a_failed_read_not_an_absent_database() {
    let bin = Bin::new();
    fs::create_dir_all(&bin.data).unwrap();
    fs::write(bin.data.join("turso-memory.json"), "{not json").unwrap();
    // No local file: refuse, write nothing.
    let out = bin.run(&["zoneout", "--session", "s1", "--doing", "x"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(payload(&out)["error"], "zoneout_db_read_failed");
    assert!(bin.local("s1").is_none());
    // With a local file: the local write stands and the failure is reported.
    bin.write_local("s1", &mut local_seed(Vec::new(), Some(old_note())));
    let out = bin.run(&["zoneout", "--session", "s1", "--doing", "y"], &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        bin.local("s1").unwrap().note.unwrap().doing.as_deref(),
        Some("y")
    );
}

#[test]
fn clear_writes_a_clearing_event_and_the_database_note_stays_hidden() {
    let bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.claim("role-a", "s1");
    let db_note = old_note();
    bin.insert_db_seed("role-a", "s1", &[], Some(&db_note));
    bin.write_local("s1", &mut local_seed(Vec::new(), Some(old_note())));

    let out = bin.run(&["zoneout", "--session", "s1", "--clear"], &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value = payload(&out);
    assert_eq!(value["db_written"], 1);
    assert_eq!(value["cleared"], true);

    let events = bin.seed_events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(
        events[1].get("note").is_none(),
        "the clearing event carries no note: {:?}",
        events[1]
    );

    // The fold now has no current seed note, and the local clear stamp hides any db note.
    let ledger = bin.ledger();
    let folded = cort::handoff::fold(
        cort::handoff_store::read_events_with(&ledger, &memory_store::project(&bin.root).unwrap())
            .unwrap(),
        now_ns(),
    );
    assert!(cort::handoff::current_seed(&folded, "s1").is_none());
    let local = bin.local("s1").unwrap();
    assert!(cort::snap_seed::resolve_note(Some(&local), Some(&db_note)).is_none());
}

#[test]
fn clear_with_no_local_file_reads_the_db_items_first_and_stamps_the_clear() {
    let bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.claim("role-a", "s1");
    bin.insert_db_seed(
        "role-a",
        "s1",
        &[bg_item("db1", "background db1: from the database")],
        Some(&old_note()),
    );
    let out = bin.run(&["zoneout", "--session", "s1", "--clear"], &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let local = bin.local("s1").expect("local seed");
    assert_eq!(
        local.items.len(),
        1,
        "the db items were read first, not shadowed"
    );
    assert!(local.note.is_none());
    assert!(local.note_cleared_at_ns.is_some());
    let events = bin.seed_events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events[1].get("note").is_none());
    assert_eq!(events[1]["items"][0]["id"], "db1");
}

#[test]
fn a_corrupt_local_file_counts_as_no_local_file_and_is_overwritten() {
    let bin = Bin::new();
    fs::create_dir_all(seed_store::seed_dir(&bin.data)).unwrap();
    fs::write(seed_store::seed_path(&bin.data, "s1"), "not json at all").unwrap();
    let out = bin.run(&["zoneout", "--session", "s1", "--doing", "fresh"], &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let local = bin.local("s1").expect("the corrupt file was overwritten");
    assert_eq!(local.note.unwrap().doing.as_deref(), Some("fresh"));
    assert!(
        local.items.is_empty(),
        "absent database: no items to read first"
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_local_file_counts_as_no_local_file_and_its_write_is_refused() {
    let bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.claim("role-a", "s1");
    fs::create_dir_all(seed_store::seed_dir(&bin.data)).unwrap();
    let target = bin.root.join("target.json");
    fs::write(&target, "{}").unwrap();
    std::os::unix::fs::symlink(&target, seed_store::seed_path(&bin.data, "s1")).unwrap();

    let out = bin.run(&["zoneout", "--session", "s1", "--doing", "x"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(payload(&out)["error"], "zoneout_local_write_failed");
    assert!(
        bin.seed_events().is_empty(),
        "no events after a failed local write"
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "{}");
}

#[cfg(unix)]
#[test]
fn a_failed_event_write_fills_db_error_appends_to_lean_and_exits_zero() {
    use std::os::unix::fs::PermissionsExt;
    let bin = Bin::new();
    bin.configure();
    bin.ledger();
    bin.claim("role-a", "s1");
    bin.claim("role-b", "s1");
    bin.write_local("s1", &mut local_seed(Vec::new(), Some(old_note())));
    // A read-only database file: SELECTs read, the seed-event INSERTs are refused.
    fs::set_permissions(&bin.db_path, fs::Permissions::from_mode(0o400)).unwrap();
    let out = bin.run(&["zoneout", "--session", "s1", "--doing", "x"], &[]);
    let lean = bin.run(
        &["zoneout", "--session", "s1", "--doing", "y", "-f", "lean"],
        &[],
    );
    fs::set_permissions(&bin.db_path, fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value = payload(&out);
    assert_eq!(value["db_written"], 0);
    assert!(
        value["db_error"].as_str().is_some_and(|s| !s.is_empty()),
        "{value}"
    );
    assert_eq!(lean.status.code(), Some(0));
    let lean = String::from_utf8_lossy(&lean.stdout);
    assert!(
        lean.starts_with("zoneout: 1 texts; local written; db 0 events; db error: "),
        "{lean}"
    );
    assert_eq!(
        bin.local("s1").unwrap().note.unwrap().doing.as_deref(),
        Some("y")
    );
}

#[test]
fn the_session_defaults_to_the_env_and_is_normalized_before_any_path() {
    let bin = Bin::new();
    let out = bin.run(
        &["zoneout", "--doing", "x"],
        &[("CORT_SESSION", "  s-env  ")],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(payload(&out)["session"], "s-env");
    assert!(bin.local("s-env").is_some());

    let out = bin.run(&["zoneout", "--session", "  s2  ", "--doing", "x"], &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(payload(&out)["session"], "s2");
    assert!(bin.local("s2").is_some());

    // No --session and no env: refused before anything is written.
    let out = bin.run(&["zoneout", "--doing", "x"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(payload(&out)["error"], "memory_error");
}

#[test]
fn no_project_counts_as_an_absent_database() {
    let bin = Bin::new();
    bin.configure();
    let elsewhere = tempfile::tempdir().unwrap();
    let root_arg = elsewhere.path().to_str().unwrap();
    let out = bin.run(
        &[
            "zoneout",
            "--session",
            "s1",
            "--doing",
            "x",
            "--root",
            root_arg,
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(bin.local("s1").is_some());
}

/// Outside its project a session's note still reaches the database of the project this machine
/// recorded for it.
#[test]
fn a_note_written_outside_the_sessions_project_reaches_that_project() {
    let bin = Bin::new();
    bin.configure();
    bin.ledger();
    let project = memory_store::project(&bin.root).unwrap();
    cort::project_candidates::record_session_project(&bin.data, "s1", &project, &bin.root);
    let elsewhere = tempfile::tempdir().unwrap();
    let root = elsewhere.path().to_str().unwrap();
    let out = bin.run(
        &["zoneout", "--session", "s1", "--next", "x", "--root", root],
        &[],
    );
    assert_eq!(payload(&out)["db_written"], 1, "{:?}", payload(&out));
    assert_eq!(bin.seed_events()[0]["note"]["next"], "x");
    assert!(bin.local("s1").is_some());
}

/// A note keeps the project it was written in: the session's record, or a later note written
/// outside any project, does not move it.
#[test]
fn a_note_keeps_the_project_it_was_written_in() {
    let bin = Bin::new();
    bin.configure();
    bin.ledger();
    let project = memory_store::project(&bin.root).unwrap();
    bin.run(&["zoneout", "--session", "s1", "--next", "x"], &[]);
    assert_eq!(bin.local("s1").unwrap().project.as_ref(), Some(&project));
    let moved = bin.root.parent().unwrap().join("moved");
    fs::create_dir(&moved).unwrap();
    cort::project_candidates::record_session_project(&bin.data, "s1", "moved-to", &moved);
    let out = bin.run(
        &[
            "zoneout",
            "--session",
            "s1",
            "--next",
            "y",
            "--root",
            moved.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(payload(&out)["db_written"], 1, "{:?}", payload(&out));
    assert_eq!(bin.local("s1").unwrap().project, Some(project));
}

/// With no database the note still remembers its project.
#[test]
fn an_unconfigured_note_records_its_project() {
    let bin = Bin::new();
    bin.run(&["zoneout", "--session", "s1", "--next", "x"], &[]);
    let project = memory_store::project(&bin.root).unwrap();
    assert_eq!(bin.local("s1").unwrap().project, Some(project));
}
