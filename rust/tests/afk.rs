//! `cort afk` (a1: table, fold, verbs, status JSON): the pure fold and prefix
//! rules, the store over the sqlite seam other memory tests use, and the real
//! binary over the file-backed seam (`CORT_TEST_WAKE_SQLITE_DB`).

use cort::afk::{self, EventKind, PresenceEvent, Status};
use cort::afk_store;
use cort::memory_store::{Ledger, LedgerError};
use cort::remote::{RemoteError, SqliteTransport, Transport};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

/// 2100-01-01T00:00:00Z as ns since the epoch (clearly future).
const FUTURE_NS: i128 = 4_102_444_800_000_000_000;
/// 2000-01-01 as ns (clearly past).
const PAST_NS: i128 = 946_684_800_000_000_000;

fn event(id: &str, kind: EventKind, at_ns: i128) -> PresenceEvent {
    PresenceEvent {
        id: id.to_string(),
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

fn assert_payload_shape(payload: &Value) {
    let object = payload.as_object().expect("status payload is an object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        ["afk", "maybe_back_at", "note", "overdue", "since", "until"],
        "payload: {payload}"
    );
    assert!(payload["afk"].is_boolean(), "afk: {payload}");
    assert!(payload["overdue"].is_boolean(), "overdue: {payload}");
    for key in ["since", "until", "note", "maybe_back_at"] {
        assert!(
            payload[key].is_string() || payload[key].is_null(),
            "{key}: {payload}"
        );
    }
}

fn assert_present(payload: &Value) {
    assert_payload_shape(payload);
    assert_eq!(payload["afk"], json!(false), "{payload}");
    assert_eq!(payload["since"], Value::Null, "{payload}");
    assert_eq!(payload["until"], Value::Null, "{payload}");
    assert_eq!(payload["note"], Value::Null, "{payload}");
    assert_eq!(payload["maybe_back_at"], Value::Null, "{payload}");
    assert_eq!(payload["overdue"], json!(false), "{payload}");
}

// ---- pure fold and prefixes ----

#[test]
fn is_prefixed_covers_each_prefix_with_leading_whitespace_and_rejects_the_rest() {
    assert_eq!(afk::WAKE_PREFIXES, ["[claudecat wake]", "[NUC wake]"]);
    for prefix in afk::WAKE_PREFIXES {
        assert!(afk::is_prefixed(prefix), "{prefix}");
        assert!(
            afk::is_prefixed(&format!("{prefix} do the thing")),
            "{prefix}"
        );
        assert!(afk::is_prefixed(&format!("   {prefix} x")), "{prefix}");
        assert!(afk::is_prefixed(&format!("\t\n {prefix} x")), "{prefix}");
    }
    assert!(!afk::is_prefixed("hello supervisor"));
    assert!(!afk::is_prefixed(""));
    assert!(!afk::is_prefixed("   "));
    assert!(!afk::is_prefixed("[claudecat wake"));
    assert!(!afk::is_prefixed("x [NUC wake] later"));
}

#[test]
fn fold_present_with_no_rows_and_after_back() {
    let present: Status = afk::fold(vec![], 100);
    assert_present(&present.payload());

    let mut away = event("a1", EventKind::Away, 10);
    away.until_ns = Some(20);
    away.note = Some("lunch".into());
    let back = event("b1", EventKind::Back, 30);
    assert_present(&afk::fold(vec![away, back], 40).payload());
}

#[test]
fn fold_afk_carries_the_newest_away_and_overdue_only_when_until_is_past() {
    let mut first = event("a1", EventKind::Away, 10);
    first.note = Some("first".into());
    let mut second = event("a2", EventKind::Away, 20);
    second.until_ns = Some(25);
    second.note = Some("second".into());
    let status = afk::fold(vec![first, second], 24);
    assert_eq!(status.since, Some(20));
    assert_eq!(status.until, Some(25));
    assert_eq!(status.note.as_deref(), Some("second"));
    assert!(!status.overdue);

    let status = afk::fold(vec![event("a1", EventKind::Away, 10)], 11);
    assert!(status.afk);
    assert_eq!(status.until, None);
    assert!(!status.overdue, "no until is never overdue");

    let mut past = event("a1", EventKind::Away, 10);
    past.until_ns = Some(15);
    assert!(afk::fold(vec![past], 16).overdue);
}

#[test]
fn fold_maybe_back_only_after_the_newest_away_and_only_while_afk() {
    // A maybe_back before the away, and one after a later back, change nothing.
    let mut away = event("a1", EventKind::Away, 100);
    away.until_ns = Some(1_000);
    let before = event("m0", EventKind::MaybeBack, 50);
    let after = event("m1", EventKind::MaybeBack, 150);
    let status = afk::fold(vec![before.clone(), after.clone(), away.clone()], 200);
    assert!(status.afk);
    assert_eq!(status.maybe_back_at, Some(150));

    // Only a maybe_back before the away: no maybe_back_at at all.
    let status = afk::fold(vec![before, away.clone()], 200);
    assert!(status.afk);
    assert_eq!(status.maybe_back_at, None);

    let back = event("b1", EventKind::Back, 300);
    let status = afk::fold(vec![away, after.clone(), back], 400);
    assert!(!status.afk);
    assert_eq!(status.maybe_back_at, None);

    // The newest of several maybe_backs after the away wins.
    let later = event("m2", EventKind::MaybeBack, 180);
    let status = afk::fold(vec![event("a1", EventKind::Away, 100), after, later], 200);
    assert_eq!(status.maybe_back_at, Some(180));
}

#[test]
fn fold_ignores_an_unknown_kind_newer_than_everything() {
    let away = event("a1", EventKind::Away, 100);
    let future = event("z9", EventKind::Unknown, 9_999);
    let status = afk::fold(vec![future, away], 200);
    assert!(status.afk);
    assert_eq!(status.since, Some(100));
    assert_eq!(status.maybe_back_at, None);
    // And an unknown newest row over a back stays present.
    let back = event("b1", EventKind::Back, 100);
    let future = event("z9", EventKind::Unknown, 9_999);
    assert!(!afk::fold(vec![back, future], 200).afk);
}

#[test]
fn fold_payload_times_are_rfc3339_and_present_lean_is_exact() {
    let status = Status {
        afk: true,
        since: Some(PAST_NS),
        until: Some(FUTURE_NS),
        note: Some("lunch".into()),
        maybe_back_at: Some(PAST_NS + 1_000_000_000),
        overdue: false,
        away_id: Some("a1".into()),
    };
    let payload = status.payload();
    assert_payload_shape(&payload);
    assert_eq!(payload["since"], json!("2000-01-01T00:00:00Z"));
    assert_eq!(payload["maybe_back_at"], json!("2000-01-01T00:00:01Z"));
    assert_eq!(payload["until"], json!("2100-01-01T00:00:00Z"));
    assert_eq!(payload["note"], json!("lunch"));

    let status = afk::fold(vec![], 0);
    assert_eq!(
        status.render_lean(),
        "supervisor: present (nobody recorded AFK)\n"
    );
}

// ---- store (sqlite seam) ----

struct Wrapped {
    inner: Arc<SqliteTransport>,
}

impl Transport for Wrapped {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        self.inner.post(url, body, headers)
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    ledger: Ledger,
    inner: Arc<SqliteTransport>,
}

impl Fixture {
    fn new() -> Self {
        let inner = Arc::new(SqliteTransport::new().unwrap());
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(Wrapped {
                inner: inner.clone(),
            }),
        )
        .unwrap();
        Fixture {
            _temp: tempfile::tempdir().unwrap(),
            ledger,
            inner,
        }
    }

    fn query(&self, sql: &str) -> Vec<Value> {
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

    fn count(&self, kind: &str) -> i64 {
        let rows = self.query(&format!(
            "SELECT COUNT(*) FROM supervisor_presence WHERE kind = '{kind}'"
        ));
        rows.first()
            .and_then(|row| row.as_array())
            .and_then(|cells| cells.first())
            .and_then(|cell| cell["value"].as_str())
            .and_then(|v| v.parse().ok())
            .unwrap_or(-1)
    }

    fn insert_row(&self, id: &str, kind: &str, at_ns: i128) {
        self.query(&format!(
            "INSERT INTO supervisor_presence VALUES ('{id}', '{kind}', {at_ns}, NULL, NULL, NULL, NULL, NULL, NULL, NULL)"
        ));
    }
}

#[test]
fn store_status_on_a_fresh_database_is_present_and_creates_the_table() {
    let fx = Fixture::new();
    let status = afk_store::status_with(&fx.ledger).unwrap();
    assert_present(&status.payload());
    assert_eq!(fx.count("away"), 0);
}

#[test]
fn store_on_off_round_trip_with_until_note_and_overdue() {
    let fx = Fixture::new();
    let status = afk_store::on_with(
        &fx.ledger,
        "going to lunch",
        Some(FUTURE_NS),
        Some("back by two"),
        Some("sess-1"),
        Some("claude-code"),
    )
    .unwrap();
    let payload = status.payload();
    assert_payload_shape(&payload);
    assert_eq!(payload["afk"], json!(true));
    assert!(payload["since"].is_string(), "{payload}");
    assert_eq!(payload["until"], json!("2100-01-01T00:00:00Z"));
    assert_eq!(payload["note"], json!("back by two"));
    assert_eq!(payload["maybe_back_at"], Value::Null);
    assert_eq!(payload["overdue"], json!(false));
    assert_eq!(fx.count("away"), 1);

    // `on` while already AFK writes a new away: since moves, a row lands.
    let again = afk_store::on_with(&fx.ledger, "still out", None, None, None, None).unwrap();
    assert_eq!(fx.count("away"), 2);
    assert!(again.since >= status.since);
    assert_eq!(again.until, None);

    // A past --until is overdue, never auto-off.
    let overdue = afk_store::on_with(&fx.ledger, "out", Some(PAST_NS), None, None, None).unwrap();
    assert!(overdue.afk);
    assert!(overdue.overdue);

    let present = afk_store::off_with(&fx.ledger, "back now", None, None).unwrap();
    assert_present(&present.payload());
    assert_present(&afk_store::status_with(&fx.ledger).unwrap().payload());
}

#[test]
fn store_off_while_present_writes_a_back_anyway() {
    let fx = Fixture::new();
    let status = afk_store::off_with(&fx.ledger, "i never left", None, None).unwrap();
    assert!(!status.afk);
    assert_eq!(fx.count("back"), 1);
}

#[test]
fn store_maybe_back_adds_maybe_back_at_once_per_away() {
    let fx = Fixture::new();
    afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap();
    let status =
        afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "abc123").unwrap();
    assert!(status.afk);
    assert!(status.maybe_back_at.is_some());
    assert!(status.payload()["maybe_back_at"].is_string());

    // Once per AFK period: a second maybe-back writes nothing.
    let again =
        afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "def456").unwrap();
    assert_eq!(again.maybe_back_at, status.maybe_back_at);
    assert_eq!(fx.count("maybe_back"), 1);

    // After `back`, the maybe-back is history: present reports null.
    afk_store::off_with(&fx.ledger, "back", None, None).unwrap();
    assert_present(&afk_store::status_with(&fx.ledger).unwrap().payload());
}

#[test]
fn store_maybe_back_while_present_writes_nothing() {
    // The hook's snapshot can be minutes stale: when the database says present (never AFK, or
    // back already), a maybe-back is not written.
    let fx = Fixture::new();
    let status =
        afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "abc123").unwrap();
    assert!(!status.afk);
    assert_eq!(fx.count("maybe_back"), 0);

    afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap();
    afk_store::off_with(&fx.ledger, "back", None, None).unwrap();
    afk_store::maybe_back_with(&fx.ledger, Some("s1"), Some("codex"), "def456").unwrap();
    assert_eq!(fx.count("maybe_back"), 0);
}

#[test]
fn store_unknown_kind_row_is_ignored_by_status() {
    let fx = Fixture::new();
    afk_store::on_with(&fx.ledger, "out", None, None, None, None).unwrap();
    fx.insert_row(
        "future99",
        "written_by_newer_cort",
        PAST_NS + 9_999_000_000_000,
    );
    let status = afk_store::status_with(&fx.ledger).unwrap();
    assert!(status.afk, "{status:?}");
}

#[test]
fn store_refusals_name_the_field_and_write_nothing() {
    let fx = Fixture::new();
    let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
    let error = afk_store::on_with(&fx.ledger, secret, None, None, None, None).unwrap_err();
    match &error {
        LedgerError::Refused {
            code,
            message,
            detail,
        } => {
            assert_eq!(*code, "afk_secret_refused");
            assert_eq!(detail["field"], json!("--quote"));
            assert!(message.contains("--quote"), "{message}");
            assert!(!message.contains(secret), "secret echoed: {message}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    let error =
        afk_store::on_with(&fx.ledger, "fine words", None, Some(secret), None, None).unwrap_err();
    match &error {
        LedgerError::Refused { code, detail, .. } => {
            assert_eq!(*code, "afk_secret_refused");
            assert_eq!(detail["field"], json!("--note"));
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    assert!(
        !afk_store::status_with(&fx.ledger).unwrap().afk,
        "a refusal writes nothing"
    );
    assert_eq!(fx.count("away"), 0);
}

#[test]
fn store_text_bounds_refuse_blank_control_separator_and_too_long() {
    let fx = Fixture::new();
    let long_ascii = "x".repeat(281);
    let long_cjk = "界".repeat(94);
    let cases: Vec<(&str, &str)> = vec![
        ("   ", "afk_text_empty"),
        ("a\tb", "afk_control_chars"),
        ("a\u{2028}b", "afk_line_separator"),
        ("a\u{2029}b", "afk_line_separator"),
        (&long_ascii, "afk_text_too_long"),
        (&long_cjk, "afk_text_too_long"),
    ];
    for (text, code) in cases {
        let error = afk_store::on_with(&fx.ledger, text, None, None, None, None).unwrap_err();
        match &error {
            LedgerError::Refused {
                code: got, detail, ..
            } => {
                assert_eq!(*got, code, "text {text:?}");
                assert_eq!(detail["field"], json!("--quote"));
            }
            other => panic!("expected Refused for {text:?}, got {other:?}"),
        }
    }
    // Exactly 280 bytes is accepted.
    let ok = afk_store::on_with(&fx.ledger, &"x".repeat(280), None, None, None, None);
    assert!(ok.is_ok(), "{ok:?}");
}

// ---- binary (file-backed sqlite seam) ----

struct Bin {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    db_path: PathBuf,
}

impl Bin {
    fn new(configured: bool) -> Self {
        let temp = tempfile::Builder::new()
            .prefix("cort-afk-")
            .tempdir()
            .unwrap();
        let root = temp.path().canonicalize().unwrap();
        let bin = Bin {
            data: root.join("data"),
            cache: root.join("cache"),
            db_path: root.join("presence.db"),
            root,
            _temp: temp,
        };
        if configured {
            bin.configure();
        }
        bin
    }

    fn configure(&self) {
        fs::create_dir_all(&self.data).unwrap();
        fs::write(
            self.data.join("turso-memory.json"),
            json!({"url": "https://example.test", "token": "test"}).to_string(),
        )
        .unwrap();
    }

    fn run(&self, args: &[&str], seam: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cort"));
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.root)
            .env("CORT_MEMORY_DIR", &self.data)
            .env("CORT_CACHE_DIR", &self.cache)
            .env("CORT_MACHINE_ID", "afk-test")
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if seam {
            command.env("CORT_TEST_WAKE_SQLITE_DB", &self.db_path);
        }
        command.output().unwrap()
    }

    fn ok_json(&self, args: &[&str]) -> Value {
        let out = self.run(args, true);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{args:?} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("json parse {e}: {}", String::from_utf8_lossy(&out.stdout)))
    }

    fn err_json(&self, args: &[&str], seam: bool) -> Value {
        let out = self.run(args, seam);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{args:?} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        serde_json::from_str(text.trim()).unwrap_or_else(|e| {
            panic!(
                "error json parse {e}: {text} / {}",
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }

    fn rows(&self) -> Vec<Value> {
        let db = rusqlite::Connection::open(self.cache.join("usage.db")).unwrap();
        let mut stmt = db
            .prepare("SELECT args_summary FROM command_log WHERE command = 'afk' ORDER BY rowid")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
            .collect()
    }

    fn db_rows(&self, sql: &str) -> Vec<Vec<String>> {
        let db = rusqlite::Connection::open(&self.db_path).unwrap();
        let mut stmt = db.prepare(sql).unwrap();
        let names = stmt.column_names().len();
        stmt.query_map([], |row| {
            (0..names)
                .map(|i| {
                    row.get::<_, Option<String>>(i)
                        .map(|v| v.unwrap_or_default())
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
    }
}

#[test]
fn cli_status_fresh_database_is_present_exact_json_in_a_non_git_dir() {
    let bin = Bin::new(true);
    assert_present(&bin.ok_json(&["afk", "status"]));
    assert_present(&bin.ok_json(&["afk", "status", "-f", "json"]));
}

#[test]
fn cli_status_without_database_config_is_an_error_exit_1() {
    let bin = Bin::new(false);
    let error = bin.err_json(&["afk", "status"], false);
    assert!(error["error"].is_string(), "{error}");
    let error = bin.err_json(&["afk", "on", "--quote", "out"], false);
    assert!(error["error"].is_string(), "{error}");
}

#[test]
fn cli_on_off_without_quote_is_refused_and_recorded() {
    let bin = Bin::new(true);
    for verb in ["on", "off"] {
        let error = bin.err_json(&["afk", verb], true);
        let text = error.to_string();
        assert!(text.contains("afk_quote_required"), "{verb}: {text}");
        assert!(text.contains("--quote"), "{verb}: {text}");
    }
    let rows = bin.rows();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (row, verb) in rows.iter().zip(["on", "off"]) {
        assert_eq!(row["v"], json!(1));
        assert_eq!(row["verb"], json!(verb));
        assert_eq!(row["quoted"], json!(false));
        assert_eq!(row["until_set"], json!(false));
        assert_eq!(row["outcome"], json!("error"));
    }
    assert_present(&bin.ok_json(&["afk", "status"]));
}

#[test]
fn cli_secret_quote_and_note_are_refused_by_field_without_echoing_text() {
    let bin = Bin::new(true);
    let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
    for args in [
        vec!["afk", "on", "--quote", secret],
        vec!["afk", "on", "--quote", "fine words", "--note", secret],
        vec!["afk", "off", "--quote", secret],
    ] {
        let out = bin.run(&args, true);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(text.contains("afk_secret_refused"), "{args:?}: {text}");
        assert!(!text.contains(secret), "secret echoed: {text}");
    }
    assert!(
        bin.run(
            &["afk", "on", "--quote", "fine words", "--note", secret],
            true
        )
        .status
        .code()
            == Some(1)
    );
    let text = String::from_utf8_lossy(
        &bin.run(
            &["afk", "on", "--quote", "fine words", "--note", secret],
            true,
        )
        .stdout,
    )
    .into_owned();
    assert!(text.contains("--note"), "{text}");
    assert_present(&bin.ok_json(&["afk", "status"]));
}

#[test]
fn cli_text_bounds_and_bad_until_are_refused() {
    let bin = Bin::new(true);
    let long = "x".repeat(281);
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["afk", "on", "--quote", "  "], "afk_text_empty"),
        (vec!["afk", "on", "--quote", "a\tb"], "afk_control_chars"),
        (
            vec!["afk", "on", "--quote", "a\u{2028}b"],
            "afk_line_separator",
        ),
        (vec!["afk", "on", "--quote", &long], "afk_text_too_long"),
        (
            vec!["afk", "on", "--quote", "ok", "--note", "   "],
            "afk_text_empty",
        ),
    ];
    for (args, code) in cases {
        let error = bin.err_json(&args, true);
        assert!(error.to_string().contains(code), "{args:?}: {error}");
    }
    let error = bin.err_json(
        &["afk", "on", "--quote", "ok", "--until", "2999-13-40"],
        true,
    );
    assert!(error.to_string().contains("remind_date_invalid"), "{error}");
    assert_present(&bin.ok_json(&["afk", "status"]));
}

#[test]
fn cli_on_status_off_story_with_rows_usage_and_lean() {
    let bin = Bin::new(true);

    let payload = bin.ok_json(&[
        "afk",
        "on",
        "--quote",
        "going to lunch",
        "--until",
        "2999-01-01+08:00",
        "--note",
        "back by two",
        "--session",
        "sess-9",
        "--harness",
        "claude-code",
    ]);
    assert_payload_shape(&payload);
    assert_eq!(payload["afk"], json!(true));
    assert_eq!(payload["until"], json!("2998-12-31T16:00:00Z"));
    assert_eq!(payload["note"], json!("back by two"));
    assert_eq!(payload["overdue"], json!(false));

    let rows =
        bin.db_rows("SELECT kind, quote, note, session, harness, host FROM supervisor_presence");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][0], "away");
    assert_eq!(rows[0][1], "going to lunch");
    assert_eq!(rows[0][2], "back by two");
    assert_eq!(rows[0][3], "sess-9");
    assert_eq!(rows[0][4], "claude-code");
    assert!(!rows[0][5].is_empty(), "host recorded: {rows:?}");

    // Lean AFK with an until.
    let out = bin.run(&["afk", "status", "-f", "lean"], true);
    let lean = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(lean.starts_with("supervisor: AFK since "), "{lean}");
    assert!(lean.contains("(until "), "{lean}");
    assert!(!lean.contains("overdue"), "{lean}");
    assert_eq!(lean.lines().count(), 1, "{lean}");

    // On while AFK writes a new away.
    let payload = bin.ok_json(&["afk", "on", "--quote", "still out"]);
    assert_eq!(payload["afk"], json!(true));
    assert_eq!(payload["until"], Value::Null);
    let out = bin.run(&["afk", "status", "-f", "lean"], true);
    let lean = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(lean.ends_with("(no time given)\n"), "{lean}");

    // A past until reads overdue, never auto-off.
    let payload = bin.ok_json(&["afk", "on", "--quote", "out", "--until", "2000-01-01+00:00"]);
    assert_eq!(payload["overdue"], json!(true));
    assert_eq!(payload["afk"], json!(true));
    let out = bin.run(&["afk", "status", "-f", "lean"], true);
    let lean = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(lean.ends_with("(overdue)\n"), "{lean}");

    // Off records the words and folds to present.
    let payload = bin.ok_json(&["afk", "off", "--quote", "back now"]);
    assert_present(&payload);
    let out = bin.run(&["afk", "status", "-f", "lean"], true);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "supervisor: present (nobody recorded AFK)\n"
    );
    let kinds = bin.db_rows("SELECT kind FROM supervisor_presence ORDER BY at_ns, id");
    assert_eq!(
        kinds.iter().map(|r| r[0].as_str()).collect::<Vec<_>>(),
        ["away", "away", "away", "back"]
    );

    // Usage rows carry §6 fields only -- never the quote or note text.
    let rows = bin.rows();
    assert!(rows.len() >= 5, "{rows:?}");
    for row in &rows {
        let mut keys: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            ["outcome", "quoted", "until_set", "v", "verb"],
            "{row}"
        );
        assert_eq!(row["v"], json!(1));
        assert_eq!(row["outcome"], json!("ok"));
    }
    assert_eq!(rows[0]["verb"], json!("on"));
    assert_eq!(rows[0]["quoted"], json!(true));
    assert_eq!(rows[0]["until_set"], json!(true));
    let joined = rows.iter().map(Value::to_string).collect::<String>();
    assert!(!joined.contains("going to lunch"), "{joined}");
    assert!(!joined.contains("back by two"), "{joined}");
}

#[test]
fn cli_off_while_present_writes_a_back_row() {
    let bin = Bin::new(true);
    let payload = bin.ok_json(&["afk", "off", "--quote", "i never left"]);
    assert_present(&payload);
    let kinds = bin.db_rows("SELECT kind FROM supervisor_presence");
    assert_eq!(kinds.len(), 1);
    assert_eq!(kinds[0][0], "back");
}

#[test]
fn cli_help_says_present_only_means_nobody_recorded_afk() {
    let bin = Bin::new(true);
    for args in [
        vec!["afk", "--help"],
        vec!["afk", "-h"],
        vec!["afk", "help"],
        vec!["afk", "status", "--help"],
    ] {
        let out = bin.run(&args, true);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
        let text = payload.to_string();
        assert!(text.contains("nobody recorded AFK"), "{args:?}: {text}");
    }
    let payload = bin.ok_json(&["afk", "--help"]);
    for verb in ["on", "off", "status"] {
        assert!(payload["commands"][verb].is_string(), "{payload}");
    }
    assert!(payload["commands"]["on"]
        .as_str()
        .unwrap()
        .contains("--quote"));
    assert!(payload["commands"]["on"]
        .as_str()
        .unwrap()
        .contains("--until"));
    // Narrowed help names the one verb.
    let payload = bin.ok_json(&["afk", "on", "--help"]);
    assert!(payload["commands"]["on"].is_string(), "{payload}");
    assert!(payload["commands"]["status"].is_null(), "{payload}");
}
