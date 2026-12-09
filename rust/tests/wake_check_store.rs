//! Tests for `cort::wake_check_store`: the `project_wake_checks` table, checked writes,
//! the verbs, and `run-checks` against the fake remote the remind tests use.

use cort::memory_store::{Ledger, LedgerError};
use cort::probe::Trust;
use cort::remote::{RemoteError, SqliteTransport, Transport};
use cort::wake_check_store::{self, AddArgs};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::process::Command;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
enum Action {
    /// Forward the post (so it commits), then lose both answers.
    ForwardThenTimeout,
    /// A connect failure: the request never left.
    NeverSent,
    /// Lose the answer without forwarding: the write never lands.
    TimeoutOnly,
}

#[derive(Default)]
struct Control {
    posts: usize,
    bodies: Vec<String>,
    next: Vec<(usize, Action)>,
}

struct Wrapped {
    inner: Arc<SqliteTransport>,
    control: Arc<Mutex<Control>>,
}

impl Transport for Wrapped {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, RemoteError> {
        let action = {
            let mut control = self.control.lock().unwrap();
            control.posts += 1;
            control
                .bodies
                .push(String::from_utf8_lossy(body).into_owned());
            control
                .next
                .iter()
                .position(|(n, _)| *n == control.posts)
                .map(|index| control.next.remove(index).1)
        };
        match action {
            Some(Action::ForwardThenTimeout) => {
                self.inner.post(url, body, headers)?;
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_status(504);
                Err(transport.post(url, body, headers).unwrap_err())
            }
            Some(Action::TimeoutOnly) => {
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_status(504);
                Err(transport.post(url, body, headers).unwrap_err())
            }
            Some(Action::NeverSent) => {
                let transport = SqliteTransport::new().unwrap();
                transport.fail_next_never_sent();
                Err(transport.post(url, body, headers).unwrap_err())
            }
            None => self.inner.post(url, body, headers),
        }
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    ledger: Ledger,
    control: Arc<Mutex<Control>>,
    inner: Arc<SqliteTransport>,
}

/// The trust file lives in the memory data directory like the reminder snapshot does;
/// every test in this file points it at one shared temp directory. That file is one per
/// machine by design, so the tests that assert on trust state serialise on this lock and
/// reset the file inside it; the others never read it.
fn memory_dir() -> &'static std::path::Path {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("CORT_MEMORY_DIR", dir.path());
        dir
    })
    .path()
}

static TRUST: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn reset_trust() {
    let _ = std::fs::remove_file(Trust::path(memory_dir()));
}

impl Fixture {
    fn new() -> Self {
        Self::with_origin("wake-checks")
    }

    fn with_origin(name: &str) -> Self {
        memory_dir();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let origin = format!("https://example.test/{name}.git");
        for args in [
            vec!["init"],
            vec!["remote", "add", "origin", origin.as_str()],
        ] {
            assert!(Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        }
        let inner = Arc::new(SqliteTransport::new().unwrap());
        let control = Arc::new(Mutex::new(Control::default()));
        let ledger = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(Wrapped {
                inner: inner.clone(),
                control: control.clone(),
            }),
        )
        .unwrap();
        Self {
            _temp: temp,
            ledger,
            control,
            inner,
        }
    }

    fn root(&self) -> &std::path::Path {
        self._temp.path()
    }

    fn arm(&self, offset: usize, action: Action) {
        let mut control = self.control.lock().unwrap();
        let post = control.posts + offset;
        control.next.push((post, action));
    }

    fn posts(&self) -> usize {
        self.control.lock().unwrap().posts
    }

    fn query(&self, sql: &str) -> Result<Vec<Value>, String> {
        let body =
            json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
                .to_string();
        let response = self
            .inner
            .post("https://example.test", body.as_bytes(), &[])
            .unwrap();
        let value: Value = serde_json::from_slice(&response).unwrap();
        if value["results"][0]["type"] != "ok" {
            return Err(value.to_string());
        }
        Ok(value["results"][0]["response"]["result"]["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    fn rows(&self) -> usize {
        self.query("SELECT id FROM project_wake_checks")
            .map(|rows| rows.len())
            .unwrap_or(0)
    }

    fn add(&self, args: AddArgs) -> Result<Value, LedgerError> {
        wake_check_store::add_with(self.root(), args, &self.ledger)
    }

    fn add_ok(&self, name: &str, probe: &str) -> Value {
        self.add(args(name, probe)).unwrap()
    }

    fn remove(&self, name: &str) -> Result<Value, LedgerError> {
        wake_check_store::remove_with(self.root(), name, None, &self.ledger)
    }

    fn list(&self) -> Value {
        wake_check_store::list_with(self.root(), None, &self.ledger).unwrap()
    }

    fn trust_all(&self) -> Value {
        wake_check_store::trust_with(self.root(), None, &self.ledger).unwrap()
    }

    fn run(&self) -> Value {
        wake_check_store::run_checks_with(self.root(), None, &self.ledger).unwrap()
    }
}

fn args(name: &str, probe: &str) -> AddArgs {
    AddArgs {
        name: name.into(),
        probe: probe.into(),
        expect: None,
        if_missing: None,
        role: None,
        harness: None,
    }
}

fn message(err: LedgerError) -> String {
    match err {
        LedgerError::Message(m) => m,
        other => panic!("expected a message, got {other:?}"),
    }
}

fn check_of(listed: &Value, name: &str) -> Value {
    listed["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == json!(name))
        .cloned()
        .unwrap_or_else(|| panic!("no check {name} in {listed}"))
}

#[test]
fn add_then_list_shows_the_check() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    let mut a = args("nuc-online", "ping -c1 nuc.local");
    a.expect = Some("bytes from".into());
    a.if_missing = Some("start the NUC".into());
    a.role = Some("coordinator".into());
    let out = f.add(a).unwrap();
    assert_eq!(out["outcome"], "added", "{out}");
    assert_eq!(out["check"]["name"], "nuc-online");
    let listed = f.list();
    let c = check_of(&listed, "nuc-online");
    assert_eq!(c["probe"], "ping -c1 nuc.local");
    assert_eq!(c["expect"], "bytes from");
    assert_eq!(c["if_missing"], "start the NUC");
    assert_eq!(c["role"], "coordinator");
    assert_eq!(c["trusted"], json!(false), "no trust file exists");
    assert_eq!(c["sha8"], Trust::sha8("ping -c1 nuc.local"));
    assert_eq!(f.rows(), 1);
    assert!(listed.get("orphan_events").is_none());
    assert!(listed.get("trust_file_invalid").is_none());
}

#[test]
fn refusals_fire_before_any_network_round_trip() {
    let f = Fixture::new();
    for (name, a) in [
        ("name", args("Bad Name", "true")),
        ("expect", {
            let mut a = args("ok-name", "true");
            a.expect = Some("([".into());
            a
        }),
        ("probe", args("ok-name", "")),
    ] {
        let err = message(f.add(a).unwrap_err());
        assert!(
            err.starts_with(&format!("wake_check_{name}_invalid"))
                || (name == "probe" && err.starts_with("wake_check_probe_empty")),
            "{name}: {err}"
        );
    }
    assert_eq!(f.posts(), 0, "a bounds refusal needs no read");
    assert_eq!(f.rows(), 0);
}

#[test]
fn latest_add_replaces_the_check() {
    let f = Fixture::new();
    f.add_ok("nuc-online", "ping -c1 nuc-old");
    let out = f.add_ok("nuc-online", "ping -c1 nuc-new");
    assert_eq!(out["outcome"], "added", "{out}");
    assert_eq!(out["check"]["probe"], "ping -c1 nuc-new");
    let listed = f.list();
    assert_eq!(listed["checks"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(check_of(&listed, "nuc-online")["probe"], "ping -c1 nuc-new");
    assert_eq!(f.rows(), 2, "both events are stored");
}

#[test]
fn remove_deletes_and_a_second_remove_refuses() {
    let f = Fixture::new();
    f.add_ok("nuc-online", "ping -c1 nuc");
    let out = f.remove("nuc-online").unwrap();
    assert_eq!(out["outcome"], "removed", "{out}");
    assert_eq!(f.list()["checks"].as_array().unwrap().len(), 0);
    let before = f.rows();
    let err = message(f.remove("nuc-online").unwrap_err());
    assert!(err.starts_with("wake_check_not_found"), "{err}");
    let err = message(f.remove("never-added").unwrap_err());
    assert!(err.starts_with("wake_check_not_found"), "{err}");
    assert_eq!(f.rows(), before);
}

#[test]
fn list_filters_by_role() {
    let f = Fixture::new();
    let mut a = args("worker-check", "true");
    a.role = Some("worker".into());
    f.add(a).unwrap();
    let mut a = args("coordinator-check", "true");
    a.role = Some("coordinator".into());
    f.add(a).unwrap();
    f.add_ok("roleless-check", "true");
    let listed = wake_check_store::list_with(f.root(), Some("coordinator"), &f.ledger).unwrap();
    let names: Vec<&str> = listed["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["coordinator-check"], "{listed}");
    // A role filter nothing carries answers empty, not an error.
    let listed = wake_check_store::list_with(f.root(), Some("ghost"), &f.ledger).unwrap();
    assert_eq!(listed["checks"].as_array().unwrap().len(), 0);
}

#[test]
fn list_marks_trusted_hashes_from_the_local_file() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    f.add_ok("nuc-online", "echo nuc-up");
    f.add_ok("other-check", "echo other");
    f.trust_all();
    let listed = f.list();
    assert_eq!(check_of(&listed, "nuc-online")["trusted"], json!(true));
    // The other machine's trust entry is per command: the second check was trusted too
    // (all-listed), so untrust it and see the marker flip.
    let hashes = BTreeSet::from([Trust::hash("echo nuc-up")]);
    Trust::write(memory_dir(), &hashes).unwrap();
    let listed = f.list();
    assert_eq!(check_of(&listed, "nuc-online")["trusted"], json!(true));
    assert_eq!(check_of(&listed, "other-check")["trusted"], json!(false));
    // An invalid trust file reads as empty and says so.
    std::fs::write(Trust::path(memory_dir()), "not json").unwrap();
    let listed = f.list();
    assert_eq!(check_of(&listed, "nuc-online")["trusted"], json!(false));
    assert_eq!(
        listed["trust_file_invalid"].as_str().unwrap().to_string(),
        "wake-trust.json is not a JSON list of SHA-256 hex strings"
    );
}

#[test]
fn trust_records_listed_hashes_and_resolves_a_prefix() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    f.add_ok("nuc-online", "echo nuc-up");
    f.add_ok("turso-reachable", "echo turso-up");
    let out = f.trust_all();
    assert_eq!(out["outcome"], "trusted", "{out}");
    assert_eq!(out["count"], 2, "{out}");
    let trust = Trust::load(memory_dir()).unwrap();
    assert!(trust.is_trusted("echo nuc-up") && trust.is_trusted("echo turso-up"));
    // A sha8 prefix resolves to the one listed hash it names.
    let prefix = &Trust::hash("echo nuc-up")[..12];
    let out = wake_check_store::trust_with(f.root(), Some(prefix), &f.ledger).unwrap();
    assert_eq!(out["outcome"], "trusted", "{out}");
    assert_eq!(
        out["count"], 2,
        "trusting one more keeps the earlier entries"
    );
    // A prefix naming nothing listed refuses, without touching the file.
    let err = message(
        wake_check_store::trust_with(f.root(), Some("ffffffffffff"), &f.ledger).unwrap_err(),
    );
    assert!(err.starts_with("wake_trust_not_found"), "{err}");
    // Too short or not hex is a usage refusal.
    for bad in ["abc", "1234567z", "nothex00000"] {
        let err =
            message(wake_check_store::trust_with(f.root(), Some(bad), &f.ledger).unwrap_err());
        assert!(
            err.starts_with("wake_trust_") && !err.starts_with("wake_trust_not_found"),
            "{bad}: {err}"
        );
    }
    let trust_after = Trust::load(memory_dir()).unwrap();
    assert_eq!(trust_after.len(), 2);
}

#[test]
fn trust_shows_exactly_what_it_trusted() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    f.add_ok("nuc-online", "echo nuc-up");
    f.add_ok("turso-reachable", "echo turso-up");
    // First trust: both hashes are newly added, each with the check name, the sha8 and
    // the full probe text -- what the operator is about to allow this machine to run.
    let out = f.trust_all();
    assert_eq!(out["outcome"], "trusted", "{out}");
    let added = out["added"].as_array().unwrap();
    assert_eq!(added.len(), 2, "{out}");
    assert_eq!(added[0]["name"], "nuc-online");
    assert_eq!(added[0]["sha8"], Trust::sha8("echo nuc-up"));
    assert_eq!(added[0]["probe"], "echo nuc-up");
    assert_eq!(added[1]["name"], "turso-reachable");
    assert_eq!(added[1]["probe"], "echo turso-up");
    assert_eq!(out["already"].as_array().unwrap().len(), 0, "{out}");
    // The lean rendering prints the same facts, one row per newly trusted hash.
    let lean = wake_check_store::render_lean("trust", &out);
    assert!(lean.starts_with("trusted 2\n"), "{lean}");
    assert!(
        lean.contains("added\tnuc-online\t") && lean.contains("echo nuc-up"),
        "{lean}"
    );
    // Trusting again adds nothing and names the earlier hashes as already trusted.
    let out = f.trust_all();
    assert_eq!(out["added"].as_array().unwrap().len(), 0, "{out}");
    let already = out["already"].as_array().unwrap();
    assert_eq!(already.len(), 2, "{out}");
    let lean = wake_check_store::render_lean("trust", &out);
    assert!(!lean.contains("added\t"), "{lean}");
    assert!(lean.contains("already\t"), "{lean}");
    // A prefix trust of one more check reports exactly that one as added.
    f.add_ok("third-check", "echo third");
    let prefix = &Trust::hash("echo third")[..12];
    let out = wake_check_store::trust_with(f.root(), Some(prefix), &f.ledger).unwrap();
    let added = out["added"].as_array().unwrap();
    assert_eq!(added.len(), 1, "{out}");
    assert_eq!(added[0]["name"], "third-check");
    assert_eq!(added[0]["probe"], "echo third");
    assert_eq!(out["count"], 3, "{out}");
}

#[test]
fn trust_refuses_to_overwrite_an_invalid_trust_file() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    f.add_ok("nuc-online", "echo nuc-up");
    std::fs::write(Trust::path(memory_dir()), "not json").unwrap();
    let err = message(wake_check_store::trust_with(f.root(), None, &f.ledger).unwrap_err());
    assert!(err.starts_with("wake_trust_file_invalid"), "{err}");
    assert!(
        err.contains(&Trust::path(memory_dir()).display().to_string()),
        "the refusal names the file: {err}"
    );
    // Nothing was written: the broken bytes survive for a human to repair.
    assert_eq!(
        std::fs::read_to_string(Trust::path(memory_dir())).unwrap(),
        "not json"
    );
    // `check list` and `run-checks` carry the report into lean as one extra line.
    let listed = f.list();
    assert!(listed["trust_file_invalid"].is_string(), "{listed}");
    let lean = wake_check_store::render_lean("check-list", &listed);
    assert!(lean.contains("trust_file_invalid\t"), "{lean}");
    let out = f.run();
    assert!(out["trust_file_invalid"].is_string(), "{out}");
    let lean = wake_check_store::render_lean("run-checks", &out);
    assert!(lean.contains("trust_file_invalid\t"), "{lean}");
    std::fs::remove_file(Trust::path(memory_dir())).unwrap();
    std::fs::create_dir(Trust::path(memory_dir())).unwrap();
    let err = message(wake_check_store::trust_with(f.root(), None, &f.ledger).unwrap_err());
    assert!(
        err.contains("wake_trust_file_invalid") && err.contains("cannot be read"),
        "{err}"
    );
    assert!(Trust::path(memory_dir()).is_dir());
    std::fs::remove_dir(Trust::path(memory_dir())).unwrap();
}

#[test]
fn a_modified_re_add_becomes_untrusted() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    f.add_ok("nuc-online", "echo nuc-v1");
    f.trust_all();
    let listed = f.list();
    assert_eq!(check_of(&listed, "nuc-online")["trusted"], json!(true));
    // The same name re-added with a different probe is a different command: its hash is
    // not the trusted one, so the check reads untrusted until it is trusted again.
    f.add_ok("nuc-online", "echo nuc-v2");
    let listed = f.list();
    let c = check_of(&listed, "nuc-online");
    assert_eq!(c["sha8"], Trust::sha8("echo nuc-v2"), "{listed}");
    assert_eq!(c["trusted"], json!(false), "{listed}");
    // Trusting again covers the new command and only it is newly added.
    let out = f.trust_all();
    let added = out["added"].as_array().unwrap();
    assert_eq!(added.len(), 1, "{out}");
    assert_eq!(added[0]["probe"], "echo nuc-v2");
    assert_eq!(check_of(&f.list(), "nuc-online")["trusted"], json!(true));
}

#[test]
fn run_checks_runs_only_trusted_probes() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    let dir = tempfile::tempdir().unwrap();
    // The marker path is embedded, quoted, not inherited through an env var: the tests of
    // this file run in parallel threads of one process.
    let secret_probe = &format!("touch '{}/untrusted-ran'; echo no", dir.path().display());
    f.add_ok("trusted-one", "echo up");
    f.add_ok("untrusted-one", secret_probe);
    // Trust exactly the first probe: the second must be listed untrusted and not run.
    Trust::write(memory_dir(), &BTreeSet::from([Trust::hash("echo up")])).unwrap();
    let out = f.run();
    assert_eq!(out["outcome"], "ran", "{out}");
    let results = out["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{out}");
    assert_eq!(results[0]["name"], "trusted-one");
    assert_eq!(results[0]["outcome"], "ok");
    assert_eq!(results[1]["name"], "untrusted-one");
    assert_eq!(results[1]["outcome"], "untrusted");
    assert_eq!(out["ok"], 1);
    assert_eq!(out["untrusted"], 1);
    assert!(
        !dir.path().join("untrusted-ran").exists(),
        "an untrusted probe must not run"
    );
    // Trust it and both run.
    f.trust_all();
    let out = f.run();
    assert_eq!(out["untrusted"], 0, "{out}");
    assert_eq!(out["ok"], 2, "{out}");
    assert!(dir.path().join("untrusted-ran").exists());
}

#[test]
fn run_checks_reports_missing_and_if_missing_text() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    let mut a = args("flaky-check", "exit 4");
    a.if_missing = Some("restart the flaky service".into());
    f.add(a).unwrap();
    f.trust_all();
    let out = f.run();
    let r = &out["results"][0];
    assert_eq!(r["outcome"], "missing", "{out}");
    assert_eq!(r["exit_code"], 4);
    assert_eq!(r["if_missing"], "restart the flaky service");
    assert_eq!(out["missing"], 1);
}

#[test]
fn run_checks_filters_by_role() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    let mut a = args("worker-check", "echo worker");
    a.role = Some("worker".into());
    f.add(a).unwrap();
    f.add_ok("coordinator-check", "echo coordinator");
    f.trust_all();
    let out = wake_check_store::run_checks_with(f.root(), Some("worker"), &f.ledger).unwrap();
    let results = out["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "{out}");
    assert_eq!(results[0]["name"], "worker-check");
}

#[test]
fn lost_response_reports_outcome_unknown() {
    let f = Fixture::new();
    f.list();
    // Post 1 reads the events, post 2 is the insert, post 3 the read-back: the insert is
    // forwarded (so it commits) and then both answers are lost.
    f.arm(2, Action::ForwardThenTimeout);
    f.arm(3, Action::ForwardThenTimeout);
    let err = f.add(args("nuc-online", "ping -c1 nuc")).unwrap_err();
    match err {
        LedgerError::OutcomeUnknown { id, .. } => {
            assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        }
        other => panic!("expected OutcomeUnknown, got {other:?}"),
    }
    assert_eq!(f.rows(), 1, "the write landed; only the answers were lost");
}

#[test]
fn lost_response_read_back_absent_is_not_recorded() {
    let f = Fixture::new();
    f.list();
    f.arm(2, Action::TimeoutOnly);
    let err = f.add(args("nuc-online", "ping -c1 nuc")).unwrap_err();
    assert!(matches!(err, LedgerError::NotRecorded { .. }), "{err:?}");
    assert_eq!(f.rows(), 0);
}

#[test]
fn a_fresh_database_provisions_the_table_and_answers_empty() {
    let f = Fixture::new();
    let listed = f.list();
    assert_eq!(listed["checks"], json!([]), "{listed}");
    let tables = f
        .query("SELECT name FROM sqlite_master WHERE type='table' AND name = 'project_wake_checks'")
        .unwrap()
        .len();
    assert_eq!(tables, 1);
    assert!(listed["project_id"].is_string());
}

#[test]
fn lean_renders_one_row_per_check_with_no_empty_field() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    let mut a = args("nuc-online", "echo up");
    a.if_missing = Some("start the NUC".into());
    a.role = Some("coordinator".into());
    f.add(a).unwrap();
    f.trust_all();
    let out = f.add_ok("plain", "exit 1");
    assert_eq!(out["outcome"], "added");
    let listed = f.list();
    let lean = wake_check_store::render_lean("check-list", &listed);
    let lines: Vec<&str> = lean.lines().collect();
    assert_eq!(lines.len(), 2, "{lean}");
    for line in &lines {
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(fields.len(), 5, "{line}");
        assert!(fields.iter().all(|f| !f.is_empty()), "{line}");
    }
    assert!(lines[0].starts_with("nuc-online\t"), "{lean}");
    assert!(lines[0].contains("trusted"), "{lean}");
    assert!(lines[1].contains("untrusted"), "{lean}");
    // The add and trust verbs print one line each.
    let out = f.add_ok("third", "true");
    let lean = wake_check_store::render_lean("check-add", &out);
    assert!(lean.starts_with("added third"), "{lean}");
    let lean = wake_check_store::render_lean("trust", &f.trust_all());
    assert!(lean.starts_with("trusted "), "{lean}");
    // run-checks prints one row per result.
    let lean = wake_check_store::render_lean("run-checks", &f.run());
    assert!(
        lean.lines().all(|l| l.split('\t').all(|f| !f.is_empty())),
        "{lean}"
    );
}

#[test]
fn lean_list_preserves_probe_control_characters_as_json() {
    let payload = json!({"checks": [
        {"name":"multi", "sha8":"12345678", "probe":"echo ok # note\nrm -rf ~"},
        {"name":"controls", "sha8":"abcdef12", "probe":"echo\t\u{1b}[31m"}
    ]});
    let rendered = wake_check_store::render_lean("check-list", &payload);
    let rows: Vec<_> = rendered.lines().collect();
    assert_eq!(rows.len(), 2);
    for (row, expected) in rows
        .iter()
        .zip(["echo ok # note\nrm -rf ~", "echo\t\u{1b}[31m"])
    {
        let fields: Vec<_> = row.split('\t').collect();
        assert_eq!(fields.len(), 5);
        assert_eq!(serde_json::from_str::<String>(fields[3]).unwrap(), expected);
    }
}

#[test]
fn trust_documentation_explains_newly_added_probe_risk() {
    let docs = include_str!("../../docs/memory.md");
    for phrase in [
        "It re-reads the shared table",
        "a probe added after that list",
        "the `added` lines record what was newly trusted",
        "any probe that was not just listed",
    ] {
        assert!(docs.contains(phrase), "missing documentation: {phrase}");
    }
}

#[test]
fn trust_refuses_while_another_holder_owns_the_lock() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    f.add_ok("locked", "echo locked");
    let lock = cort::upgrade::try_exclusive_lock(&memory_dir().join("wake-trust.lock")).unwrap();
    let err = message(wake_check_store::trust_with(f.root(), None, &f.ledger).unwrap_err());
    assert!(err.contains("wake_trust_lock_busy"), "{err}");
    assert!(!Trust::path(memory_dir()).exists());
    drop(lock);
    assert_eq!(f.trust_all()["added"].as_array().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn trust_keeps_its_lock_while_loading_the_file() {
    use std::io::Write;
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    f.add_ok("locked", "echo locked");
    let path = Trust::path(memory_dir());
    assert!(Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap()
        .success());
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            // Opening the writer completes only after trust opens the FIFO for reading. Keep it
            // open so that read_to_string cannot finish while the lock is examined.
            let mut writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            let attempt = cort::upgrade::try_exclusive_lock(&memory_dir().join("wake-trust.lock"));
            let held = matches!(attempt, Err(cort::upgrade::LockError::AdmissionBusy));
            drop(attempt);
            writer.write_all(b"[]").unwrap();
            drop(writer);
            held
        });
        let result = wake_check_store::trust_with(f.root(), None, &f.ledger);
        let held = worker.join().unwrap();
        assert!(result.is_ok(), "{result:?}");
        assert!(held, "trust released its lock before finishing the read");
    });
}

#[test]
fn an_error_result_carries_no_if_missing_text() {
    let _guard = TRUST.lock().unwrap();
    reset_trust();
    let f = Fixture::new();
    let mut a = args("broken-check", "echo up");
    a.if_missing = Some("start the NUC".into());
    f.add(a).unwrap();
    f.trust_all();
    // The shell cannot be spawned: an `error`, which is cort's failure to run the probe,
    // never the checked thing being absent -- so no if-missing instruction attaches.
    let out = wake_check_store::run_checks_with_shell(
        f.root(),
        None,
        &f.ledger,
        "/nonexistent-cort-shell-xyz",
    )
    .unwrap();
    assert_eq!(out["outcome"], "ran", "{out}");
    let r = &out["results"][0];
    assert_eq!(r["outcome"], "error", "{out}");
    assert!(
        r["reason"]
            .as_str()
            .unwrap_or("")
            .contains("/nonexistent-cort-shell-xyz"),
        "{out}"
    );
    assert!(
        r.get("if_missing").is_none(),
        "error must carry no if_missing: {out}"
    );
    assert_eq!(out["error"], 1, "{out}");
    // The lean row still has no empty field.
    let lean = wake_check_store::render_lean("run-checks", &out);
    assert!(lean.contains("broken-check\terror\t"), "{lean}");
    assert!(
        lean.lines().all(|l| l.split('\t').all(|f| !f.is_empty())),
        "{lean}"
    );
}

#[test]
fn alias_add_counts_wake_checks_and_remove_refuses_to_split_a_check() {
    use cort::memory_store::{alias_add_with, alias_remove_with, AliasFrom};
    let old = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // An old project holding only wake checks is accepted by `alias add`.
    let f = Fixture::new();
    f.add_ok("nuc-online", "echo up");
    f.query(&format!("UPDATE project_wake_checks SET project = '{old}'"))
        .unwrap();
    let added = alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    assert_eq!(added.outcome, "linked");
    assert_eq!(
        wake_check_store::list_with(f.root(), None, &f.ledger).unwrap()["checks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // All events of `nuc-online` are on `old`: `alias remove` succeeds.
    alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();

    // `add` on old and `remove` on current for the same check name refuses with `alias_in_use`.
    let f = Fixture::new();
    f.add_ok("nuc-online", "echo up");
    f.query(&format!("UPDATE project_wake_checks SET project = '{old}'"))
        .unwrap();
    alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    wake_check_store::remove_with(f.root(), "nuc-online", None, &f.ledger).unwrap();
    let err = message(
        alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap_err(),
    );
    assert!(err.starts_with("alias_in_use"), "{err}");
    assert!(err.contains("wake check nuc-online"), "{err}");

    // Disjoint check names separate cleanly.
    let f = Fixture::new();
    f.add_ok("nuc-online", "echo up");
    f.query(&format!("UPDATE project_wake_checks SET project = '{old}'"))
        .unwrap();
    f.add_ok("db-up", "echo db");
    alias_add_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
    alias_remove_with(f.root(), AliasFrom::Project(old.into()), &f.ledger).unwrap();
}

#[test]
fn a_wake_check_write_that_never_left_is_not_recorded_with_no_read_back() {
    let f = Fixture::new();
    f.list();
    let before = f.control.lock().unwrap().posts;
    // Post 1 reads the events, post 2 is the insert; a read-back would be post 3.
    f.arm(2, Action::NeverSent);
    let err = f.add(args("nuc-online", "ping -c1 nuc")).unwrap_err();
    assert!(matches!(err, LedgerError::NotRecorded { .. }), "{err:?}");
    assert_eq!(f.control.lock().unwrap().posts, before + 2);
    assert_eq!(f.rows(), 0);
}
