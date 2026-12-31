//! `cort memory archive|restore|mark-wrong|use` and `lifecycle on|off` against the fake transport
//! only; no test touches the network or a shared database.

use cort::lifecycle_store::{
    act_with, act_with_scope, render_lean, switch_with, switch_with_scope, use_with, Release,
    Scope, Verb,
};
use cort::memory_store::{self, Ledger, LedgerError};
use cort::remote::{SqliteTransport, Transport};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

const NS: i128 = 1_000_000_000;
const DAY: i128 = 86_400 * NS;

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
    next: Vec<(usize, Action)>,
    sent: Vec<String>,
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
    ) -> Result<Vec<u8>, cort::remote::RemoteError> {
        let action = {
            let mut control = self.control.lock().unwrap();
            control.posts += 1;
            control
                .sent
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
    inner: Arc<SqliteTransport>,
    control: Arc<Mutex<Control>>,
    now: i128,
}

fn now_ns() -> i128 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    i128::try_from(nanos).unwrap()
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("decision.md"), "one\ntwo\nthree\n").unwrap();
        for args in [
            vec!["init"],
            vec!["add", "decision.md"],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "source",
            ],
            vec!["remote", "add", "origin", "https://example.test/ledger.git"],
        ] {
            assert!(Command::new("git")
                .current_dir(temp.path())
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
        let f = Self {
            _temp: temp,
            ledger,
            inner,
            control,
            now: now_ns(),
        };
        f.ledger.read(&f.project()).unwrap();
        f
    }

    /// A fixture whose project was switched on 30 days ago.
    fn enabled() -> Self {
        let f = Self::new();
        f.lifecycle("on000001", "on", None, f.now - 30 * DAY);
        f
    }

    fn root(&self) -> &Path {
        self._temp.path()
    }

    /// Fail the `offset`-th ledger post from now (1 = the next one).
    fn arm(&self, offset: usize, action: Action) {
        let mut control = self.control.lock().unwrap();
        let post = control.posts + offset;
        control.next.push((post, action));
    }

    /// Every request body the ledger sent that writes to the lifecycle table.
    fn lifecycle_writes(&self) -> Vec<String> {
        let control = self.control.lock().unwrap();
        control
            .sent
            .iter()
            .filter(|b| b.contains("project_memory_lifecycle") && b.contains("INSERT"))
            .cloned()
            .collect()
    }

    fn project(&self) -> String {
        memory_store::project(self.root()).unwrap()
    }

    fn query(&self, sql: &str) -> Value {
        let body =
            json!({"requests":[{"type":"execute","stmt":{"sql":sql,"args":[]}},{"type":"close"}]})
                .to_string();
        let response = self
            .inner
            .post("https://example.test", body.as_bytes(), &[])
            .unwrap();
        let value: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(value["results"][0]["type"], "ok", "{value}");
        value
    }

    fn entry(&self, id: &str, key: &str, claim: &str, at_ns: i128) {
        self.entry_with(id, key, claim, at_ns, json!({}));
    }

    fn entry_with(&self, id: &str, key: &str, claim: &str, at_ns: i128, extra: Value) {
        let mut entry = json!({"id":id,"key":key,"claim":claim,"source":format!(".cort-unsourced/{id}"),
            "source_line":1,"source_sha256":"","unsourced":true,"recorded_at":at_ns.to_string()});
        for (k, v) in extra.as_object().unwrap() {
            entry[k] = v.clone();
        }
        self.query(&format!(
            "INSERT INTO project_memory VALUES ('{}', '{id}', '{}')",
            self.project(),
            entry.to_string().replace('\'', "''")
        ));
    }

    /// An entry stored under an explicit project id (a foreign namespace, or the global one).
    fn entry_under(&self, project: &str, id: &str, key: &str, claim: &str, at_ns: i128) {
        let entry = json!({"id":id,"key":key,"claim":claim,"source":format!(".cort-unsourced/{id}"),
            "source_line":1,"source_sha256":"","unsourced":true,"recorded_at":at_ns.to_string()});
        self.query(&format!(
            "INSERT INTO project_memory VALUES ('{project}', '{id}', '{}')",
            entry.to_string().replace('\'', "''")
        ));
    }

    /// A lifecycle event stored under an explicit project id.
    fn lifecycle_under(
        &self,
        project: &str,
        id: &str,
        kind: &str,
        entry: Option<&str>,
        at_ns: i128,
    ) {
        let event = json!({"id":id,"kind":kind,"entry":entry,"recorded_at":at_ns.to_string()});
        self.query(&format!(
            "INSERT INTO project_memory_lifecycle VALUES ('{project}', '{id}', '{}')",
            event.to_string().replace('\'', "''")
        ));
    }

    /// How many ledger posts have been sent so far (a pre-network refusal must not move it).
    fn posts(&self) -> usize {
        self.control.lock().unwrap().posts
    }

    /// Recorded one day ago: short-term, not yet expired.
    fn short(&self, id: &str) {
        self.entry(id, &format!("k-{id}"), "plain claim", self.now - DAY);
    }

    /// Recorded 20 days ago under a 30-day-old epoch: short-term and expired.
    fn due(&self, id: &str) {
        self.entry(id, &format!("k-{id}"), "plain claim", self.now - 20 * DAY);
    }

    /// Recorded 45 days ago: long-term, not yet a forgetting candidate.
    fn long(&self, id: &str) {
        self.entry(id, &format!("k-{id}"), "plain claim", self.now - 45 * DAY);
    }

    fn lifecycle(&self, id: &str, kind: &str, entry: Option<&str>, at_ns: i128) {
        let event = json!({"id":id,"kind":kind,"entry":entry,"recorded_at":at_ns.to_string()});
        self.query(&format!(
            "INSERT INTO project_memory_lifecycle VALUES ('{}', '{id}', '{}')",
            self.project(),
            event.to_string().replace('\'', "''")
        ));
    }

    fn bodies(&self) -> Vec<Value> {
        let value = self.query("SELECT body FROM project_memory_lifecycle ORDER BY id");
        value["results"][0]["response"]["result"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| serde_json::from_str(row[0]["value"].as_str().unwrap()).unwrap())
            .collect()
    }

    fn count(&self) -> usize {
        self.bodies().len()
    }

    fn act(
        &self,
        verb: Verb,
        id: &str,
        release: Release,
        note: Option<&str>,
    ) -> Result<Value, LedgerError> {
        act_with(
            self.root(),
            &self.ledger,
            verb,
            id,
            release,
            note.map(str::to_string),
        )
    }

    fn plain(&self, verb: Verb, id: &str) -> Result<Value, LedgerError> {
        self.act(verb, id, none(), None)
    }

    fn act_scope(
        &self,
        verb: Verb,
        id: &str,
        release: Release,
        note: Option<&str>,
        scope: Scope,
    ) -> Result<Value, LedgerError> {
        act_with_scope(
            self.root(),
            &self.ledger,
            verb,
            id,
            release,
            note.map(str::to_string),
            scope,
        )
    }
}

fn stored(id_clip: &str) -> Scope {
    Scope {
        project: Some(id_clip.to_string()),
        global: false,
    }
}

fn global() -> Scope {
    Scope {
        project: None,
        global: true,
    }
}

fn none() -> Release {
    Release {
        superseded_by: None,
        quote: None,
    }
}

fn by(id: &str) -> Release {
    Release {
        superseded_by: Some(id.to_string()),
        quote: None,
    }
}

fn quoted(text: &str) -> Release {
    Release {
        superseded_by: None,
        quote: Some(text.to_string()),
    }
}

/// `<code>: <message>` of a refusal.
fn message(result: Result<Value, LedgerError>) -> String {
    match result {
        Err(LedgerError::Refused { code, message, .. }) => format!("{code}: {message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn refusal(result: Result<Value, LedgerError>) -> (&'static str, Value) {
    match result {
        Err(LedgerError::Refused { code, detail, .. }) => (code, detail),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The number in a one-cell count(*) answer (the transport may carry it as a number or text).
fn count_of(v: &Value) -> u64 {
    let cell = &v["results"][0]["response"]["result"]["rows"][0][0];
    cell["value"]
        .as_u64()
        .or_else(|| cell["value"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("count cell has no number: {cell} in {v}"))
}

fn state(v: &Value) -> &str {
    v["entry"]["state"].as_str().unwrap()
}

#[test]
fn each_verb_writes_one_insert_or_ignore() {
    let f = Fixture::enabled();
    // Full ids are longer than the 8-character prefixes the calls use.
    f.short("aaaaaaa1f0");
    f.short("aaaaaaa2f0");
    f.long("bbbbbbb1f0");
    let start = f.count();

    let v = f.plain(Verb::Archive, "aaaaaaa1").unwrap();
    assert_eq!(state(&v), "archived");
    assert_eq!(v["entry"]["id"], "aaaaaaa1f0");
    assert_eq!(f.count(), start + 1);

    let v = f.plain(Verb::Archive, "bbbbbbb1").unwrap();
    assert_eq!(state(&v), "archived");
    assert_eq!(f.count(), start + 2);

    let v = f.plain(Verb::Restore, "bbbbbbb1").unwrap();
    assert_eq!(state(&v), "active");
    assert_eq!(f.count(), start + 3);

    // A `drop` stored by an older cort: the fold honours it and `restore` still undoes it.
    f.lifecycle("drop0001", "drop", Some("aaaaaaa2f0"), f.now - 1);
    assert_eq!(f.count(), start + 4);

    let v = f
        .act(Verb::Restore, "aaaaaaa2", none(), Some("kept after all"))
        .unwrap();
    assert_eq!(state(&v), "active");
    assert_eq!(f.count(), start + 5);

    let bodies = f.bodies();
    let kinds: Vec<&str> = bodies
        .iter()
        .filter(|b| b["kind"] != "on")
        .map(|b| b["kind"].as_str().unwrap())
        .collect();
    for kind in ["archive", "restore", "drop"] {
        assert!(kinds.contains(&kind), "{kind} in {kinds:?}");
    }
    let last_restore = bodies
        .iter()
        .find(|b| b["kind"] == "restore" && b["entry"] == "aaaaaaa2f0")
        .unwrap();
    assert_eq!(last_restore["note"], "kept after all");
    assert!(last_restore["recorded_machine"].is_string());
    assert_eq!(last_restore["id"].as_str().unwrap().len(), 16);
    // Every stored event names the full entry id, never the prefix typed.
    for b in bodies.iter().filter(|b| b["kind"] != "on") {
        assert!(b["entry"].as_str().unwrap().ends_with("f0"), "{b}");
    }
    // One INSERT OR IGNORE per verb, and only those wrote to the table.
    let writes = f.lifecycle_writes();
    assert_eq!(writes.len(), 4, "{writes:?}");
    for w in &writes {
        assert!(
            w.contains("INSERT OR IGNORE INTO project_memory_lifecycle"),
            "{w}"
        );
    }
}

#[test]
fn refusals_write_nothing() {
    let f = Fixture::enabled();
    f.long("bbbbbbb1");
    f.entry("cccccc01", "k-user-thing", "who", f.now - DAY);
    f.entry("abcdef01aa", "k-amb-a", "x", f.now - DAY);
    f.entry("abcdef01bb", "k-amb-b", "x", f.now - DAY);
    f.entry("dddddd01", "k-old", "old", f.now - DAY);
    f.entry_with(
        "dddddd02",
        "k-old",
        "new",
        f.now - DAY,
        json!({"supersedes":"dddddd01"}),
    );
    let before = f.count();
    let cases: Vec<(&str, Result<Value, LedgerError>)> = vec![
        ("memory_id_unknown", f.plain(Verb::Archive, "deadbeef")),
        ("memory_id_unknown", f.plain(Verb::Archive, "zz")),
        ("memory_id_ambiguous", f.plain(Verb::Archive, "abcdef01")),
        (
            "memory_entry_superseded",
            f.plain(Verb::Archive, "dddddd01"),
        ),
        (
            "memory_lifecycle_not_allowed",
            f.plain(Verb::Restore, "bbbbbbb1"),
        ),
        (
            "memory_archive_needs_release",
            f.plain(Verb::Archive, "cccccc01"),
        ),
        (
            "memory_quote_invalid",
            f.act(Verb::Archive, "cccccc01", quoted(""), None),
        ),
        (
            "memory_release_unexpected",
            f.act(Verb::Restore, "abcdef01aa", quoted("words"), None),
        ),
        (
            "memory_release_unexpected",
            f.act(Verb::Restore, "bbbbbbb1", by("cccccc01"), None),
        ),
        (
            "memory_archive_needs_release",
            f.act(
                Verb::Archive,
                "cccccc01",
                Release {
                    superseded_by: Some("abcdef01aa".into()),
                    quote: Some("words".into()),
                },
                None,
            ),
        ),
        (
            "memory_quote_invalid",
            f.act(Verb::Archive, "cccccc01", quoted("\u{200b}\u{200b}"), None),
        ),
        (
            "memory_quote_invalid",
            f.act(Verb::Archive, "cccccc01", quoted("..."), None),
        ),
        (
            "memory_note_invalid",
            f.act(Verb::Archive, "abcdef01aa", none(), Some(&"n".repeat(301))),
        ),
    ];
    for (code, result) in cases {
        let m = message(result);
        assert!(m.starts_with(code), "wanted {code}: {m}");
    }
    let not_allowed = message(f.plain(Verb::Restore, "bbbbbbb1"));
    assert!(
        not_allowed.contains("state=active") && not_allowed.contains("archive"),
        "{not_allowed}"
    );
    // The structured detail an agent acts on.
    let (code, detail) = refusal(f.plain(Verb::Restore, "bbbbbbb1"));
    assert_eq!(code, "memory_lifecycle_not_allowed");
    assert_eq!(detail["state"], "active");
    assert_eq!(detail["allowed"], json!(["archive", "mark-wrong"]));
    let (code, detail) = refusal(f.plain(Verb::Archive, "dddddd01"));
    assert_eq!(code, "memory_entry_superseded");
    assert_eq!(detail["successor"], "dddddd02");
    let (code, detail) = refusal(f.plain(Verb::Archive, "abcdef01"));
    assert_eq!(code, "memory_id_ambiguous");
    assert_eq!(detail["matches"], json!(["abcdef01aa", "abcdef01bb"]));
    assert_eq!(f.count(), before);
}

#[test]
fn off_switch_on_a_never_enabled_project_is_unchanged() {
    let f = Fixture::new();
    let out = switch_with(f.root(), &f.ledger, false, Some("why".into())).unwrap();
    assert_eq!(out["outcome"], "unchanged");
    assert_eq!(out["enabled"], false);
    assert_eq!(out["note_recorded"], false);
    assert_eq!(render_lean("lifecycle", &out), "unchanged off\n");
    assert_eq!(f.count(), 0);
}

#[test]
fn superseded_chain_names_the_active_successor() {
    let f = Fixture::enabled();
    f.entry("aaaaaaa1", "k-chain", "one", f.now - 3 * DAY);
    f.entry_with(
        "aaaaaaa2",
        "k-chain",
        "two",
        f.now - 2 * DAY,
        json!({"supersedes":"aaaaaaa1"}),
    );
    f.entry_with(
        "aaaaaaa3",
        "k-chain",
        "three",
        f.now - DAY,
        json!({"supersedes":"aaaaaaa2"}),
    );
    let (code, detail) = refusal(f.plain(Verb::Archive, "aaaaaaa1"));
    assert_eq!(code, "memory_entry_superseded");
    assert_eq!(detail["successor"], "aaaaaaa3");
}

#[test]
fn lean_keeps_the_unreadable_count() {
    let f = Fixture::enabled();
    f.short("aaaaaaa1");
    f.query(&format!(
        "INSERT INTO project_memory_lifecycle VALUES ('{}', 'bad00001', 'not json')",
        f.project()
    ));
    let v = f.plain(Verb::Archive, "aaaaaaa1").unwrap();
    assert_eq!(v["lifecycle_unreadable"], 1);
    assert_eq!(
        render_lean("archive", &v),
        "archived aaaaaaa1 archived lifecycle_unreadable=1\n"
    );
}

#[test]
fn write_failure_paths() {
    // Post 1 is the read, post 2 the insert, post 3 the read-back.
    let f = Fixture::enabled();
    f.short("aaaaaaa1");
    f.arm(2, Action::ForwardThenTimeout);
    let before = f.count();
    let v = f.plain(Verb::Archive, "aaaaaaa1").unwrap();
    assert_eq!(state(&v), "archived");
    assert_eq!(f.count(), before + 1);

    f.short("aaaaaaa2");
    f.arm(2, Action::TimeoutOnly);
    let before = f.count();
    match f.plain(Verb::Archive, "aaaaaaa2") {
        Err(LedgerError::NotRecorded { .. }) => {}
        other => panic!("expected NotRecorded, got {other:?}"),
    }
    assert_eq!(f.count(), before);

    f.arm(2, Action::ForwardThenTimeout);
    f.arm(3, Action::ForwardThenTimeout);
    match f.plain(Verb::Archive, "aaaaaaa2") {
        Err(LedgerError::OutcomeUnknown { id, key, .. }) => {
            assert_eq!(id.len(), 16);
            assert_eq!(key.as_deref(), Some("aaaaaaa2"));
        }
        other => panic!("expected OutcomeUnknown, got {other:?}"),
    }
    assert_eq!(f.count(), before + 1);
}

#[test]
fn switch_write_failure_paths() {
    let f = Fixture::new();
    f.arm(2, Action::ForwardThenTimeout);
    let out = switch_with(f.root(), &f.ledger, true, None).unwrap();
    assert_eq!(out["outcome"], "lifecycle_on");
    assert_eq!(f.count(), 1);

    f.arm(2, Action::TimeoutOnly);
    match switch_with(f.root(), &f.ledger, false, None) {
        Err(LedgerError::NotRecorded { .. }) => {}
        other => panic!("expected NotRecorded, got {other:?}"),
    }
    assert_eq!(f.count(), 1);

    f.arm(2, Action::ForwardThenTimeout);
    f.arm(3, Action::ForwardThenTimeout);
    match switch_with(f.root(), &f.ledger, false, None) {
        Err(LedgerError::OutcomeUnknown { id, key, .. }) => {
            assert_eq!(id.len(), 16);
            assert_eq!(key, None);
        }
        other => panic!("expected OutcomeUnknown, got {other:?}"),
    }
    // It landed: re-running is safe and answers `unchanged`.
    assert_eq!(f.count(), 2);
    let again = switch_with(f.root(), &f.ledger, false, None).unwrap();
    assert_eq!(again["outcome"], "unchanged");
    assert_eq!(f.count(), 2);
}

#[test]
fn disabled_project_writes_nothing_but_on() {
    let f = Fixture::new();
    f.short("aaaaaaa1");
    for verb in [Verb::Archive, Verb::Restore] {
        let m = message(f.plain(verb, "aaaaaaa1"));
        assert!(m.starts_with("memory_lifecycle_off"), "{m}");
        assert!(m.contains("cort memory lifecycle on"), "{m}");
    }
    assert_eq!(f.count(), 0);

    let on = switch_with(f.root(), &f.ledger, true, None).unwrap();
    assert_eq!(on["outcome"], "lifecycle_on");
    assert_eq!(f.count(), 1);
    // Already on: nothing is written again.
    let again = switch_with(f.root(), &f.ledger, true, None).unwrap();
    assert_eq!(again["outcome"], "unchanged");
    assert_eq!(f.count(), 1);

    assert_eq!(
        state(&f.plain(Verb::Archive, "aaaaaaa1").unwrap()),
        "archived"
    );
    let off = switch_with(f.root(), &f.ledger, false, Some("pause".into())).unwrap();
    assert_eq!(off["outcome"], "lifecycle_off");
    let n = f.count();
    let m = message(f.plain(Verb::Archive, "aaaaaaa1"));
    assert!(m.starts_with("memory_lifecycle_off"), "{m}");
    assert_eq!(f.count(), n);
}

#[test]
fn guard_user_in_key() {
    let f = Fixture::enabled();
    f.entry("aaaaaaa1", "the-USER-pick", "plain", f.now - 45 * DAY);
    let before = f.count();
    let m = message(f.plain(Verb::Archive, "aaaaaaa1"));
    assert!(m.starts_with("memory_archive_needs_release"), "{m}");
    assert_eq!(f.count(), before);
    let v = f
        .act(
            Verb::Archive,
            "aaaaaaa1",
            quoted("drop it, said the user"),
            None,
        )
        .unwrap();
    assert_eq!(state(&v), "archived");
    assert_eq!(f.count(), before + 1);
}

#[test]
fn guard_user_in_claim() {
    let f = Fixture::enabled();
    f.entry("aaaaaaa1", "k-plain", "the user chose A", f.now - DAY);
    let m = message(f.plain(Verb::Archive, "aaaaaaa1"));
    assert!(m.starts_with("memory_archive_needs_release"), "{m}");
    let v = f
        .act(Verb::Archive, "aaaaaaa1", quoted("not needed"), None)
        .unwrap();
    assert_eq!(state(&v), "archived");
    let bodies = f.bodies();
    let archive = bodies.iter().find(|b| b["kind"] == "archive").unwrap();
    assert_eq!(archive["quote"], "not needed");
}

#[test]
fn guard_cjk_terms() {
    let f = Fixture::enabled();
    f.entry("aaaaaaa1", "k-a", "使用者決定用 A", f.now - 45 * DAY);
    f.entry("aaaaaaa2", "用戶-偏好", "plain", f.now - 45 * DAY);
    for id in ["aaaaaaa1", "aaaaaaa2"] {
        let m = message(f.plain(Verb::Archive, id));
        assert!(m.starts_with("memory_archive_needs_release"), "{id}: {m}");
    }
    // A non-user entry needs no release.
    f.long("bbbbbbb1");
    assert_eq!(
        state(&f.plain(Verb::Archive, "bbbbbbb1").unwrap()),
        "archived"
    );
}

#[test]
fn superseded_by_self_hidden_superseded_unknown_refused() {
    let f = Fixture::enabled();
    f.entry("aaaaaaa1", "k-user-a", "x", f.now - 45 * DAY);
    f.long("bbbbbbb1"); // not a user entry
    f.long("hhhhhhh1");
    f.entry("dddddd01", "k-old", "old", f.now - DAY);
    f.entry_with(
        "dddddd02",
        "k-old",
        "new",
        f.now - DAY,
        json!({"supersedes":"dddddd01"}),
    );
    f.plain(Verb::Archive, "hhhhhhh1").unwrap();
    let before = f.count();
    // Refused for a user entry and for one that mentions nobody: a given --superseded-by must be valid.
    for id in ["aaaaaaa1", "bbbbbbb1"] {
        for target in ["aaaaaaa1", "bbbbbbb1", "hhhhhhh1", "dddddd01"] {
            if target == id {
                let m = message(f.act(Verb::Archive, id, by(target), None));
                assert!(m.starts_with("memory_archive_needs_release"), "{m}");
                continue;
            }
            if target == "aaaaaaa1" || target == "bbbbbbb1" {
                continue; // a valid, active, distinct target
            }
            let m = message(f.act(Verb::Archive, id, by(target), None));
            assert!(
                m.starts_with("memory_archive_needs_release") && m.contains(target),
                "{id} -> {target}: {m}"
            );
        }
        let m = message(f.act(Verb::Archive, id, by("deadbeef"), None));
        assert!(m.starts_with("memory_id_unknown"), "{m}");
    }
    assert_eq!(f.count(), before);

    // A valid target, given as a prefix, is stored as the full resolved id.
    f.entry("eeeeeeee99", "k-new", "replacement", f.now - DAY);
    let v = f
        .act(Verb::Archive, "aaaaaaa1", by("eeeeeeee"), None)
        .unwrap();
    assert_eq!(state(&v), "archived");
    let bodies = f.bodies();
    let archive = bodies
        .iter()
        .find(|b| b["kind"] == "archive" && b["entry"] == "aaaaaaa1")
        .unwrap();
    assert_eq!(archive["superseded_by"], "eeeeeeee99");
}

/// Review Focus 3: a target that is itself due for review is active and not hidden, so it is
/// allowed.
#[test]
fn superseded_by_old_entry_allowed() {
    let f = Fixture::enabled();
    f.entry("aaaaaaa1", "k-user-a", "x", f.now - 45 * DAY);
    f.due("eeeeeee1f0");
    let v = f
        .act(Verb::Archive, "aaaaaaa1", by("eeeeeee1"), None)
        .unwrap();
    assert_eq!(state(&v), "archived");
    let bodies = f.bodies();
    let archive = bodies
        .iter()
        .find(|b| b["kind"] == "archive" && b["entry"] == "aaaaaaa1")
        .unwrap();
    assert_eq!(archive["superseded_by"], "eeeeeee1f0");
}

#[test]
fn quote_empty_blank_601_bytes_refused() {
    let f = Fixture::enabled();
    f.entry("aaaaaaa1", "k-user-a", "x", f.now - 45 * DAY);
    let before = f.count();
    for bad in ["", "   \n\t ", &"a".repeat(601)] {
        let m = message(f.act(Verb::Archive, "aaaaaaa1", quoted(bad), None));
        assert!(m.starts_with("memory_quote_invalid"), "{m}");
    }
    // 601 bytes in fewer characters is still too long.
    let wide = "用".repeat(201);
    assert_eq!(wide.len(), 603);
    let m = message(f.act(Verb::Archive, "aaaaaaa1", quoted(&wide), None));
    assert!(m.starts_with("memory_quote_invalid"), "{m}");
    assert_eq!(f.count(), before);
    let v = f
        .act(Verb::Archive, "aaaaaaa1", quoted(&"a".repeat(600)), None)
        .unwrap();
    assert_eq!(state(&v), "archived");
}

#[test]
fn prefix_exact_non_hex_id() {
    let f = Fixture::enabled();
    f.entry("imported-note", "k-imp", "plain", f.now - DAY);
    let v = f.plain(Verb::Archive, "imported-note").unwrap();
    assert_eq!(v["entry"]["id"], "imported-note");
    // A prefix of it is not hex, so it names nothing.
    let m = message(f.plain(Verb::Archive, "imported"));
    assert!(m.starts_with("memory_id_unknown"), "{m}");
}

#[test]
fn prefix_ambiguous() {
    let f = Fixture::enabled();
    f.entry("abcdef01aa", "k-a", "x", f.now - DAY);
    f.entry("abcdef01bb", "k-b", "x", f.now - DAY);
    let before = f.count();
    let m = message(f.plain(Verb::Archive, "abcdef01"));
    assert!(m.starts_with("memory_id_ambiguous"), "{m}");
    assert!(m.contains("abcdef01aa") && m.contains("abcdef01bb"), "{m}");
    assert_eq!(f.count(), before);
    let v = f.plain(Verb::Archive, "abcdef01a").unwrap();
    assert_eq!(v["entry"]["id"], "abcdef01aa");
}

#[test]
fn prefix_of_superseded_entry_refused_with_successor() {
    let f = Fixture::enabled();
    f.entry("dddddd01aa", "k-old", "old", f.now - DAY);
    f.entry_with(
        "dddddd02bb",
        "k-old",
        "new",
        f.now - DAY,
        json!({"supersedes":"dddddd01aa"}),
    );
    let before = f.count();
    let m = message(f.plain(Verb::Archive, "dddddd01"));
    assert!(m.starts_with("memory_entry_superseded"), "{m}");
    assert!(m.contains("dddddd02bb"), "{m}");
    assert_eq!(f.count(), before);
}

#[test]
fn write_stamps_after_later_event() {
    let f = Fixture::enabled();
    f.long("bbbbbbb1");
    let later = f.now + DAY;
    f.lifecycle("arc00001", "archive", Some("bbbbbbb1"), later);
    let v = f.plain(Verb::Restore, "bbbbbbb1").unwrap();
    assert_eq!(state(&v), "active");
    let bodies = f.bodies();
    let restore = bodies.iter().find(|b| b["kind"] == "restore").unwrap();
    assert_eq!(restore["recorded_at"], (later + 1).to_string());
}

#[test]
fn switch_stamps_after_a_later_switch_event() {
    let f = Fixture::enabled();
    let later = f.now + DAY;
    f.lifecycle("off00001", "off", None, later);
    let out = switch_with(f.root(), &f.ledger, true, None).unwrap();
    assert_eq!(out["outcome"], "lifecycle_on");
    let bodies = f.bodies();
    let on = bodies
        .iter()
        .filter(|b| b["kind"] == "on")
        .max_by_key(|b| b["recorded_at"].as_str().unwrap().parse::<i128>().unwrap())
        .unwrap();
    assert_eq!(on["recorded_at"], (later + 1).to_string());
}

#[test]
fn lean_lines_have_no_empty_field() {
    let f = Fixture::enabled();
    f.short("aaaaaaa1");
    let v = f.plain(Verb::Archive, "aaaaaaa1").unwrap();
    let line = render_lean("archive", &v);
    assert_eq!(line, "archived aaaaaaa1 archived\n");
    let on = switch_with(f.root(), &f.ledger, false, None).unwrap();
    assert_eq!(render_lean("lifecycle", &on), "lifecycle_off\n");
    let off_again = switch_with(f.root(), &f.ledger, false, None).unwrap();
    assert_eq!(render_lean("lifecycle", &off_again), "unchanged off\n");
    switch_with(f.root(), &f.ledger, true, None).unwrap();
    let on_again = switch_with(f.root(), &f.ledger, true, None).unwrap();
    assert_eq!(render_lean("lifecycle", &on_again), "unchanged on\n");
}

#[test]
fn a_lifecycle_write_that_never_left_is_not_recorded_with_no_read_back() {
    let f = Fixture::new();
    let before = f.control.lock().unwrap().posts;
    // Post 1 reads, post 2 is the insert; a read-back would be post 3.
    f.arm(2, Action::NeverSent);
    match switch_with(f.root(), &f.ledger, true, None) {
        Err(LedgerError::NotRecorded { .. }) => {}
        other => panic!("expected NotRecorded, got {other:?}"),
    }
    assert_eq!(f.control.lock().unwrap().posts, before + 2);
    assert_eq!(f.count(), 0);
}

#[test]
fn mark_wrong_needs_evidence_and_prunes_immediately() {
    let f = Fixture::enabled();
    f.short("aaaaaaa1f0");
    let start = f.count();

    // No evidence: refused from the arguments alone — no post, no write (a3).
    let posts = f.posts();
    let (code, _) = refusal(f.plain(Verb::Wrong, "aaaaaaa1"));
    assert_eq!(code, "memory_wrong_needs_evidence");
    assert_eq!(f.posts(), posts);
    assert_eq!(f.count(), start);
    // Both evidence forms at once: the same refusal, still pre-network.
    let (code, _) = refusal(f.act(
        Verb::Wrong,
        "aaaaaaa1",
        Release {
            superseded_by: Some("aaaaaaa1".into()),
            quote: Some("the source says otherwise".into()),
        },
        None,
    ));
    assert_eq!(code, "memory_wrong_needs_evidence");
    assert_eq!(f.posts(), posts);
    // A blank quote is refused by the shared quote rule before any write.
    let (code, _) = refusal(f.act(Verb::Wrong, "aaaaaaa1", quoted("..."), None));
    assert_eq!(code, "memory_quote_invalid");
    // --note over 300 bytes: refused before any write (a18).
    let (code, _) = refusal(f.act(
        Verb::Wrong,
        "aaaaaaa1",
        quoted("the source says otherwise"),
        Some(&"n".repeat(301)),
    ));
    assert_eq!(code, "memory_note_invalid");
    assert_eq!(f.count(), start);

    // With evidence it lands wrong, in one write, and the lean line names the state.
    let v = f
        .act(
            Verb::Wrong,
            "aaaaaaa1",
            quoted("source line 3 contradicts this"),
            Some("checked against decision.md"),
        )
        .unwrap();
    assert_eq!(v["outcome"], "marked_wrong");
    assert_eq!(state(&v), "wrong");
    assert_eq!(f.count(), start + 1);
    assert_eq!(
        render_lean("mark-wrong", &v),
        "marked_wrong aaaaaaa1f0 wrong\n"
    );
    let bodies = f.bodies();
    let wrong = bodies.iter().find(|b| b["kind"] == "wrong").unwrap();
    assert_eq!(wrong["quote"], "source line 3 contradicts this");
    assert_eq!(wrong["note"], "checked against decision.md");

    // Already wrong: unchanged, nothing written (a3).
    let v = f
        .act(Verb::Wrong, "aaaaaaa1", quoted("still wrong"), None)
        .unwrap();
    assert_eq!(v["outcome"], "unchanged");
    assert_eq!(state(&v), "wrong");
    assert_eq!(f.count(), start + 1);
    assert_eq!(
        render_lean("mark-wrong", &v),
        "unchanged aaaaaaa1f0 wrong\n"
    );

    // Archive FROM wrong is refused, naming restore as the only way back (a4).
    let (code, detail) = refusal(f.plain(Verb::Archive, "aaaaaaa1"));
    assert_eq!(code, "memory_lifecycle_not_allowed");
    assert_eq!(detail["state"], "wrong");
    assert_eq!(detail["allowed"], json!(["restore"]));
    assert_eq!(f.count(), start + 1);

    // Restore is the deliberate way back; the wrong event stays in history (a4).
    let v = f.plain(Verb::Restore, "aaaaaaa1").unwrap();
    assert_eq!(state(&v), "active");
    assert_eq!(f.count(), start + 2);
    assert!(f.bodies().iter().any(|b| b["kind"] == "wrong"));
}

#[test]
fn mark_wrong_successor_evidence_names_wrong_not_archive() {
    let f = Fixture::enabled();
    // A user-mentioning entry: archive would demand release evidence; mark-wrong demands
    // evidence of every entry, and a bad successor names mark-wrong's own code (§6.1).
    f.entry("d00d0001f0", "k-user", "the user chose A", f.now - DAY);
    let (code, _) = refusal(f.act(Verb::Wrong, "d00d0001", by("d00d0001"), None));
    assert_eq!(code, "memory_wrong_needs_evidence");
    // A valid successor covers the entry: marked wrong with the successor filed.
    f.short("bbbbbbb1f0");
    let v = f
        .act(Verb::Wrong, "d00d0001", by("bbbbbbb1"), None)
        .unwrap();
    assert_eq!(state(&v), "wrong");
    assert_eq!(v["event"]["superseded_by"], "bbbbbbb1f0");
}

#[test]
fn mark_wrong_from_archived_lands_wrong_and_recall_all_shows_its_quote() {
    let f = Fixture::enabled();
    f.long("bbbbbbb1f0");
    f.plain(Verb::Archive, "bbbbbbb1").unwrap();
    // Discovering an archived entry was wrong, not merely old, reclassifies it (a4).
    let v = f
        .act(
            Verb::Wrong,
            "bbbbbbb1",
            quoted("never true: see decision.md"),
            None,
        )
        .unwrap();
    assert_eq!(state(&v), "wrong");

    // recall --all shows the hidden entry well enough to restore it: id, state and quote.
    let all = serde_json::to_value(
        memory_store::recall_all_with(f.root(), "plain claim", &f.ledger, true).unwrap(),
    )
    .unwrap();
    let hit = &all["hits"][0];
    assert_eq!(hit["id"], "bbbbbbb1f0", "{all}");
    assert_eq!(hit["lifecycle"], "wrong", "{all}");
    assert_eq!(hit["quote"], "never true: see decision.md", "{all}");
    let restored = f.plain(Verb::Restore, "bbbbbbb1").unwrap();
    assert_eq!(state(&restored), "active");
}

#[test]
fn mark_wrong_on_lifecycle_off_project_is_refused() {
    let f = Fixture::new();
    f.short("aaaaaaa1f0");
    let (code, _) = refusal(f.act(Verb::Wrong, "aaaaaaa1", quoted("evidence"), None));
    assert_eq!(code, "memory_lifecycle_off");
    let m = message(f.act(Verb::Wrong, "aaaaaaa1", quoted("evidence"), None));
    assert!(m.contains("lifecycle on"), "{m}");
}

#[test]
fn project_scope_loads_a_foreign_namespace_verbatim() {
    let f = Fixture::enabled();
    // The global namespace under its one stored digest (a2' mechanism proof).
    let g = memory_store::global_project().to_string();
    assert_eq!(g.len(), 64);
    assert!(
        g.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{g}"
    );
    f.entry_under(
        &g,
        "610b0001f0",
        "k-global",
        "alpha global claim",
        f.now - DAY,
    );
    f.lifecycle_under(&g, "gon000001", "on", None, f.now - 2 * DAY);

    // From this (foreign) root, --project names the global namespace verbatim: the event
    // lands under the stored digest, never a re-digest of it.
    let v = f
        .act_scope(
            Verb::Wrong,
            "610b0001",
            quoted("wrong everywhere"),
            None,
            stored(&g),
        )
        .unwrap();
    assert_eq!(state(&v), "wrong");
    let stored_rows = f.query(&format!(
        "SELECT count(*) FROM project_memory_lifecycle WHERE project = '{g}' AND body LIKE '%\"wrong\"%'"
    ));
    assert_eq!(count_of(&stored_rows), 1, "{stored_rows}");

    // --scope global is the same binding: restore through it brings the entry back.
    let v = f
        .act_scope(Verb::Restore, "610b0001", none(), None, global())
        .unwrap();
    assert_eq!(state(&v), "active");
    // And archive through --project still works on the restored entry.
    let v = f
        .act_scope(Verb::Archive, "610b0001", none(), None, stored(&g))
        .unwrap();
    assert_eq!(state(&v), "archived");

    // lifecycle on/off bind the named namespace the same way.
    let other = "b".repeat(64);
    let on = switch_with_scope(f.root(), &f.ledger, true, None, stored(&other)).unwrap();
    assert_eq!(on["outcome"], "lifecycle_on");
    let rows = f.query(&format!(
        "SELECT count(*) FROM project_memory_lifecycle WHERE project = '{other}' AND body LIKE '%\"on\"%'"
    ));
    assert_eq!(count_of(&rows), 1, "{rows}");
    let off = switch_with_scope(f.root(), &f.ledger, false, None, global()).unwrap();
    assert_eq!(off["outcome"], "lifecycle_off");

    // Malformed digests and both-flags are refused from the arguments alone (a2'):
    // no post leaves, nothing is written.
    let posts = f.posts();
    let (code, _) = refusal(f.act_scope(
        Verb::Wrong,
        "610b0001",
        quoted("evidence"),
        None,
        stored("not-a-digest"),
    ));
    assert_eq!(code, "memory_project_invalid");
    let (code, _) = refusal(f.act_scope(
        Verb::Wrong,
        "610b0001",
        quoted("evidence"),
        None,
        Scope {
            project: Some("A".repeat(64)),
            global: false,
        },
    ));
    assert_eq!(
        code, "memory_project_invalid",
        "uppercase is not a stored digest"
    );
    let (code, _) = refusal(f.act_scope(
        Verb::Wrong,
        "610b0001",
        quoted("evidence"),
        None,
        Scope {
            project: Some(g.clone()),
            global: true,
        },
    ));
    assert_eq!(code, "memory_scope_conflict");
    let (code, _) = refusal(switch_with_scope(
        f.root(),
        &f.ledger,
        true,
        None,
        stored("short"),
    ));
    assert_eq!(code, "memory_project_invalid");
    assert_eq!(f.posts(), posts);
}

#[test]
fn archive_scope_global_from_foreign_project_stores_under_global_digest() {
    // Acceptance a9: a foreign session archives a global by id; the event lands under
    // GLOBAL_PROJECT only, the origin project is untouched, and a user-mentioning global
    // still needs a release (quote or successor).
    let f = Fixture::enabled();
    let g = memory_store::global_project().to_string();
    f.lifecycle_under(&g, "gon000005", "on", None, f.now - 30 * DAY);
    f.entry_under(
        &g,
        "610b0008f0",
        "k-global-plain",
        "plain global claim",
        f.now - 3 * DAY,
    );
    f.entry_under(
        &g,
        "610b0009f0",
        "k-global-user",
        "the user adopted this rule",
        f.now - 3 * DAY,
    );
    // Same claim shape in the caller's own ledger, under a different id: unaffected.
    f.entry(
        "eeeeeee8f0",
        "k-global-plain",
        "plain global claim",
        f.now - 3 * DAY,
    );

    let (code, _) = refusal(f.act_scope(Verb::Archive, "610b0009", none(), None, global()));
    assert_eq!(code, "memory_archive_needs_release");

    let v = f
        .act_scope(Verb::Archive, "610b0008", none(), None, global())
        .unwrap();
    assert_eq!(state(&v), "archived");
    let global_rows = f.query(&format!(
        "SELECT count(*) FROM project_memory_lifecycle WHERE project = '{g}' AND body LIKE '%\"archive\"%'"
    ));
    assert_eq!(count_of(&global_rows), 1, "{global_rows}");
    let caller_rows = f.query(&format!(
        "SELECT count(*) FROM project_memory_lifecycle WHERE project = '{}' AND body LIKE '%\"archive\"%'",
        f.project()
    ));
    assert_eq!(count_of(&caller_rows), 0, "{caller_rows}");
    // The caller's same-shaped entry is still active there.
    assert!(f.plain(Verb::Archive, "eeeeeee8").is_ok());
}

#[test]
fn tier_verb_on_off_global_namespace_names_the_scope_global_switch() {
    // #20 §5.1: until the global namespace is switched on, tier verbs refuse
    // `memory_lifecycle_off` naming that switch — never the caller's bare `lifecycle on`.
    let f = Fixture::new();
    let g = memory_store::global_project().to_string();
    f.entry_under(&g, "610b0010f0", "k-global-off", "plain", f.now - DAY);
    let (code, _) = refusal(f.act_scope(Verb::Archive, "610b0010", none(), None, global()));
    assert_eq!(code, "memory_lifecycle_off");
    let m = message(f.act_scope(Verb::Archive, "610b0010", none(), None, global()));
    assert!(m.contains("lifecycle on --scope global"), "{m}");
}

// ---------------------------------------------------------------------------------------------
// 2c t2: `cort memory use <id>` — the cited channel. One `use` row per (entry's own project,
// entry, UTC day) through the single memory_store writer; superseded and hidden entries
// refuse; lifecycle on/off is irrelevant (2c §2.3). Temp transport only, never the ledger.
// ---------------------------------------------------------------------------------------------

/// The `project_memory_use` rows as `(project, entry, day, kind)` text tuples.
fn use_rows(f: &Fixture) -> Vec<(String, String, String, String)> {
    let v =
        f.query("SELECT project, entry, day, kind FROM project_memory_use ORDER BY project, entry");
    v["results"][0]["response"]["result"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let cell = |i: usize| row[i]["value"].as_str().unwrap_or_default().to_string();
            (cell(0), cell(1), cell(2), cell(3))
        })
        .collect()
}

fn use_ok(f: &Fixture, id: &str) -> Value {
    use_with(f.root(), &f.ledger, id, Scope::default()).unwrap()
}

#[test]
fn use_writes_todays_row_and_a_same_day_repeat_reports_already() {
    let f = Fixture::enabled();
    f.short("aaaaaaa1");
    let v = use_ok(&f, "aaaaaaa1");
    assert_eq!(v["outcome"], "used");
    assert_eq!(v["already"], false);
    assert_eq!(v["entry"]["id"], "aaaaaaa1");
    assert_eq!(v["project"], f.project());
    assert_eq!(render_lean("use", &v), "used aaaaaaa1\n");
    let rows = use_rows(&f);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, f.project());
    assert_eq!(rows[0].1, "aaaaaaa1");
    assert_eq!(rows[0].2.len(), 10, "YYYY-MM-DD day: {rows:?}");
    assert_eq!(rows[0].2, v["day"].as_str().unwrap());
    assert_eq!(rows[0].3, "use");

    // Same day again: still `used`, now with `already: true`, and still one row (PK dedup).
    let again = use_ok(&f, "aaaaaaa1");
    assert_eq!(again["outcome"], "used");
    assert_eq!(again["already"], true);
    assert_eq!(use_rows(&f).len(), 1);
}

#[test]
fn use_works_on_a_lifecycle_off_project() {
    // Lifecycle on/off is irrelevant to the write (2c §2.3): no `memory_lifecycle_off`.
    let f = Fixture::new();
    f.short("aaaaaaa1");
    let v = use_ok(&f, "aaaaaaa1");
    assert_eq!(v["outcome"], "used");
    assert_eq!(use_rows(&f).len(), 1);
}

#[test]
fn use_refuses_hidden_superseded_unknown_and_ambiguous_ids() {
    let f = Fixture::enabled();
    // Archived entry: hidden, refuses, and takes no trail.
    f.short("aaaaaaa1");
    f.lifecycle("arc00001", "archive", Some("aaaaaaa1"), f.now - DAY);
    let (code, detail) = refusal(use_with(f.root(), &f.ledger, "aaaaaaa1", Scope::default()));
    assert_eq!(code, "memory_entry_hidden");
    assert_eq!(detail["state"], "archived");

    // Wrong-marked entry: same refusal, naming its state.
    f.short("bbbbbbb1");
    f.act(Verb::Wrong, "bbbbbbb1", quoted("evidence"), None)
        .unwrap();
    let (code, detail) = refusal(use_with(f.root(), &f.ledger, "bbbbbbb1", Scope::default()));
    assert_eq!(code, "memory_entry_hidden");
    assert_eq!(detail["state"], "wrong");

    // Superseded id: refused naming the successor (strengthening it silently would credit
    // an entry the agent did not cite).
    f.entry("ccccccc3aa", "k-chain", "plain claim", f.now - 2 * DAY);
    f.entry_with(
        "ccccccc3bb",
        "k-chain",
        "plain claim",
        f.now - DAY,
        json!({"supersedes": "ccccccc3aa"}),
    );
    let (code, detail) = refusal(use_with(
        f.root(),
        &f.ledger,
        "ccccccc3aa",
        Scope::default(),
    ));
    assert_eq!(code, "memory_entry_superseded");
    assert_eq!(detail["successor"], "ccccccc3bb");

    // Unknown and ambiguous prefixes name their refusals (1a's resolution rule).
    let (code, _) = refusal(use_with(f.root(), &f.ledger, "eeeeeee8", Scope::default()));
    assert_eq!(code, "memory_id_unknown");
    f.entry("abcd1234aa", "k-a", "plain claim", f.now - DAY);
    f.entry("abcd1234bb", "k-b", "plain claim", f.now - DAY);
    let (code, _) = refusal(use_with(f.root(), &f.ledger, "abcd1234", Scope::default()));
    assert_eq!(code, "memory_id_ambiguous");

    assert!(use_rows(&f).is_empty(), "no refusal wrote a row");
}

#[test]
fn use_scope_conflict_and_malformed_project_refuse_before_any_round_trip() {
    let f = Fixture::enabled();
    f.short("aaaaaaa1");
    let before = f.posts();
    let (code, _) = refusal(use_with(
        f.root(),
        &f.ledger,
        "aaaaaaa1",
        Scope {
            project: Some("a".repeat(64)),
            global: true,
        },
    ));
    assert_eq!(code, "memory_scope_conflict");
    let (code, _) = refusal(use_with(
        f.root(),
        &f.ledger,
        "aaaaaaa1",
        Scope {
            project: Some("nope".into()),
            global: false,
        },
    ));
    assert_eq!(code, "memory_project_invalid");
    assert_eq!(f.posts(), before, "both refusals are pre-network");
    assert!(use_rows(&f).is_empty());
}

#[test]
fn use_keys_the_row_by_the_entrys_own_project_alias_sibling_and_global() {
    // Alias sibling (2c §1/D5): the entry lives under the sibling id; called from the
    // caller's project through the alias, its row lands under the sibling's own project.
    let f = Fixture::new();
    let sibling = "siblingproj";
    f.query(&format!(
        "INSERT INTO project_aliases VALUES ('{sibling}', '{}', 'now', 'test')",
        f.project()
    ));
    f.entry_under(sibling, "aaaaaaa1aa", "k-sib", "plain claim", f.now - DAY);
    let v = use_ok(&f, "aaaaaaa1");
    assert_eq!(v["project"], sibling);
    let rows = use_rows(&f);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, sibling);
    assert_eq!(rows[0].1, "aaaaaaa1aa");

    // Global (a8): `--scope global` resolves under `GLOBAL_PROJECT`, and the row lands
    // there; the same id is unknown from the caller's own component.
    let g = memory_store::global_project().to_string();
    f.entry_under(&g, "ddddddd4aa", "k-glob", "plain claim", f.now - DAY);
    let (code, _) = refusal(use_with(f.root(), &f.ledger, "ddddddd4", Scope::default()));
    assert_eq!(code, "memory_id_unknown");
    let v = use_with(f.root(), &f.ledger, "ddddddd4", global()).unwrap();
    assert_eq!(v["outcome"], "used");
    assert_eq!(v["project"], g);
    let rows = use_rows(&f);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows
        .iter()
        .any(|r| r.0 == g && r.1 == "ddddddd4aa" && r.3 == "use"));
}

fn seed_use(f: &Fixture, project: &str, entry: &str, at_ns: i128, kind: &str) {
    let day = cort::memory_tiers::utc_iso(at_ns)[..10].to_string();
    f.query(&format!(
        "INSERT INTO project_memory_use VALUES ('{project}', '{entry}', '{day}', '{kind}')"
    ));
}

// ---------------------------------------------------------------------------------------------
// #52: `list` shows the hidden state or the stage as the tier. Temp transport only.
// ---------------------------------------------------------------------------------------------

fn list_report(f: &Fixture) -> cort::memory_tiers::Report {
    memory_store::list_report_with(f.root(), &f.ledger, None, f.now).unwrap()
}

fn list_entry<'a>(v: &'a Value, id: &str) -> &'a Value {
    v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == id)
        .unwrap_or_else(|| panic!("{id} not listed: {v}"))
}

fn clear_sent(f: &Fixture) {
    f.control.lock().unwrap().sent.clear();
}

/// Request bodies sent since the last clear that read the use table.
fn use_read_bodies(f: &Fixture) -> Vec<String> {
    f.control
        .lock()
        .unwrap()
        .sent
        .iter()
        .filter(|b| b.contains("project_memory_use"))
        .cloned()
        .collect()
}

#[test]
fn list_shows_the_stage_as_the_tier_and_reads_one_bounded_trail() {
    let f = Fixture::enabled();
    f.short("aaaaaaa1f0");
    f.due("ddddddd1f0");
    f.long("bbbbbbb1f0");
    f.long("ccccccc1f0");
    f.plain(Verb::Archive, "ccccccc1").unwrap();
    seed_use(&f, &f.project(), "bbbbbbb1f0", f.now - DAY, "hit");
    seed_use(&f, &f.project(), "bbbbbbb1f0", f.now - 2 * DAY, "use");
    clear_sent(&f);
    let report = list_report(&f);
    assert_eq!(use_read_bodies(&f).len(), 1);
    let v = report.to_json();
    for (id, tier) in [
        ("aaaaaaa1f0", "short_term"),
        ("ddddddd1f0", "rare"),
        ("bbbbbbb1f0", "long_term"),
        ("ccccccc1f0", "archived"),
    ] {
        assert_eq!(list_entry(&v, id)["tier"], tier, "{v}");
    }
    assert_eq!(v["summary"]["long_term"], 1, "{v}");
    assert_eq!(v["summary"]["short_term"], 1, "{v}");
    assert_eq!(v["summary"]["rare"], 1, "{v}");
    assert_eq!(v["summary"]["hidden"], 1, "{v}");
    assert!(
        v.get("epoch").is_none() && v.get("score_basis").is_none(),
        "{v}"
    );
    let header = report.lean();
    let header = header.lines().next().unwrap();
    assert!(
        header.starts_with("active=3 long_term=1 short_term=1 rare=1 "),
        "{header}"
    );
    for row in report.lean().lines().skip(1) {
        assert_eq!(row.split('\t').count(), 8, "{row:?}");
    }
}

#[test]
fn list_with_an_unreadable_trail_claims_no_stage() {
    let f = Fixture::enabled();
    f.due("ddddddd1f0");
    f.query(&format!(
        "INSERT INTO project_memory_use VALUES ('{}', 'ddddddd1f0', 'not-a-day', 'use')",
        f.project()
    ));
    let report = list_report(&f);
    let v = report.to_json();
    assert_eq!(v["stages"], "unreadable", "{v}");
    assert_eq!(list_entry(&v, "ddddddd1f0")["tier"], "unstaged", "{v}");
    for count in ["long_term", "short_term", "rare"] {
        assert!(v["summary"].get(count).is_none(), "{count}: {v}");
    }
    assert!(
        report.lean().contains(" stages=unreadable "),
        "{}",
        report.lean()
    );
}

#[test]
fn list_refuses_an_epoch_with_the_lifecycle_on() {
    let f = Fixture::enabled();
    let epoch = Some(("2026-11-14".to_string(), f.now - 10 * DAY));
    match memory_store::list_report_with(f.root(), &f.ledger, epoch, f.now) {
        Err(LedgerError::Message(m)) => assert!(m.starts_with("memory_list_epoch_unused"), "{m}"),
        other => panic!("{:?}", other.map(|r| r.to_json())),
    }
}

/// Another machine's plain connection to the same database: no faults, no bookkeeping.
struct Plain(Arc<SqliteTransport>);

impl Transport for Plain {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, cort::remote::RemoteError> {
        self.0.post(url, body, headers)
    }
}

/// The other machine's racing write, shared with the transport that runs it: called with the
/// INSERT-carrying post's 1-based ordinal just before that post is forwarded (#34).
type RacingWrite = Arc<Mutex<Box<dyn FnMut(usize) + Send + Sync>>>;

/// Runs another machine's write just before each INSERT into the lifecycle table is forwarded
/// (#34): the write lands between this machine's fold read and its event INSERT. `inserts`
/// counts the INSERT-carrying posts, so a test can tell the first from a later one.
struct Racing {
    inner: Arc<SqliteTransport>,
    write: RacingWrite,
    inserts: Arc<Mutex<usize>>,
}

impl Transport for Racing {
    fn post(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, cort::remote::RemoteError> {
        if String::from_utf8_lossy(body).contains("INSERT OR IGNORE INTO project_memory_lifecycle")
        {
            let nth = {
                let mut inserts = self.inserts.lock().unwrap();
                *inserts += 1;
                *inserts
            };
            (self.write.lock().unwrap())(nth);
        }
        self.inner.post(url, body, headers)
    }
}

/// A ledger over the fixture's database whose every lifecycle INSERT is preceded by `write`,
/// called with the INSERT's 1-based ordinal. The INSERT-post count comes back.
fn racing_inserts(
    inner: &Arc<SqliteTransport>,
    write: Box<dyn FnMut(usize) + Send + Sync>,
) -> (Ledger, Arc<Mutex<usize>>) {
    let inserts = Arc::new(Mutex::new(0));
    let ledger = Ledger::with_transport(
        "https://example.test",
        "test",
        Box::new(Racing {
            inner: inner.clone(),
            write: Arc::new(Mutex::new(write)),
            inserts: inserts.clone(),
        }),
    )
    .unwrap();
    (ledger, inserts)
}

/// Link `old` to the current project, as a repository rename would leave behind.
fn link_old(f: &Fixture, old: &str) {
    f.query(&format!(
        "INSERT INTO project_aliases VALUES ('{old}', '{}', 'now', 'test')",
        f.project()
    ));
}

/// The other machine's alias removal through the real remove path on a plain second Ledger
/// over the same database (#34): nothing has crossed the pair at the moment it runs, so it
/// unlinks.
fn remove_alias(
    inner: &Arc<SqliteTransport>,
    root: &Path,
    old: String,
) -> Box<dyn FnMut(usize) + Send + Sync> {
    let inner = inner.clone();
    let root = root.to_path_buf();
    Box::new(move |nth| {
        assert_eq!(nth, 1, "the removal lands before the first INSERT only");
        let second = Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(Plain(inner.clone())),
        )
        .unwrap();
        memory_store::alias_remove_with(
            &root,
            memory_store::AliasFrom::Project(old.clone()),
            &second,
        )
        .unwrap();
    })
}

/// The entry's folded state under `project`'s component, at the fixture's `now`.
fn fold_state(f: &Fixture, project: &str, id: &str) -> Option<String> {
    let (data, rows) = f.ledger.read_with_lifecycle(project).unwrap();
    let view = cort::memory_lifecycle::fold(&data, rows.events, rows.unreadable);
    view.entries.get(id).map(|s| s.state.as_str().to_string())
}

/// #34: another machine removed the project alias between mark-wrong's fold read and its
/// INSERT. The unconditional INSERT landed anyway: the command answered `marked_wrong`, the
/// entry stayed visible in the old component, and the event folded there as an orphan naming
/// an entry the ledger lacks.
#[test]
fn mark_wrong_after_a_racing_alias_remove_refuses_reference_moved() {
    let f = Fixture::enabled();
    let old = "3".repeat(64);
    f.entry_under(&old, "e3400001f0", "k-old", "plain claim", f.now - DAY);
    link_old(&f, &old);
    let before = f.count();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), old.clone()));
    match act_with(
        f.root(),
        &racing,
        Verb::Wrong,
        "e3400001",
        quoted("the user corrected it"),
        None,
    ) {
        Err(LedgerError::Refused { code, message, .. }) => {
            assert_eq!(code, "reference_moved", "{message}");
            assert!(message.contains("run it again"), "{message}");
        }
        other => panic!("expected reference_moved, got {other:?}"),
    }
    assert_eq!(f.count(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
    // Re-linked, the entry still stands un-wrong and orphan-free in the old component.
    link_old(&f, &old);
    assert_eq!(
        fold_state(&f, &old, "e3400001f0").as_deref(),
        Some("active")
    );
}

/// #34: a parent event written under the current project whose named parent lives on the far
/// side -- the child stays in reach, the parent does not, and the guard must still refuse.
#[test]
fn superseded_by_on_the_far_side_refuses_reference_moved() {
    let f = Fixture::enabled();
    let old = "4".repeat(64);
    f.entry("c3400002f0", "k-child", "plain claim", f.now - DAY);
    f.entry_under(
        &old,
        "b3400003f0",
        "k-cover",
        "plain claim",
        f.now - 45 * DAY,
    );
    link_old(&f, &old);
    let before = f.count();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), old.clone()));
    match act_with(
        f.root(),
        &racing,
        Verb::Archive,
        "c3400002",
        Release {
            superseded_by: Some("b3400003".into()),
            quote: None,
        },
        None,
    ) {
        Err(LedgerError::Refused { code, message, .. }) => {
            assert_eq!(code, "reference_moved", "{message}");
            assert!(message.contains("run it again"), "{message}");
        }
        other => panic!("expected reference_moved, got {other:?}"),
    }
    assert_eq!(f.count(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
    link_old(&f, &old);
    assert_eq!(
        fold_state(&f, &f.project(), "c3400002f0").as_deref(),
        Some("active")
    );
}

/// #34's honest case: an event for an entry stored under the old project id, written while
/// the alias still stands, must keep landing -- the guard reads the whole component, so it
/// must not refuse what the fold could see.
#[test]
fn mark_wrong_across_an_intact_alias_still_lands() {
    let f = Fixture::enabled();
    let old = "6".repeat(64);
    f.entry_under(
        &old,
        "e3400004f0",
        "k-old-intact",
        "plain claim",
        f.now - DAY,
    );
    link_old(&f, &old);
    let before = f.count();
    let v = act_with(
        f.root(),
        &f.ledger,
        Verb::Wrong,
        "e3400004",
        quoted("wrong everywhere"),
        None,
    )
    .unwrap();
    assert_eq!(state(&v), "wrong");
    assert_eq!(f.count(), before + 1);
    // The event landed under the current id while the entry lives under the old one.
    let rows = f.query(&format!(
        "SELECT count(*) FROM project_memory_lifecycle WHERE project = '{}' AND body LIKE '%\"kind\":\"wrong\"%'",
        f.project()
    ));
    assert_eq!(count_of(&rows), 1, "{rows}");
    assert_eq!(fold_state(&f, &old, "e3400004f0").as_deref(), Some("wrong"));
}

/// #50 item 5: `parent` and `tag` rows already stand in the shared table and an older cort may
/// still write them. A ledger holding them answers recall, list and review exactly as the same
/// ledger without them, and the rows themselves stay.
#[test]
fn stored_parent_and_tag_rows_change_no_recall_or_list_answer() {
    let f = Fixture::enabled();
    f.short("aaaaaaa1f0");
    f.due("ddddddd1f0");
    f.long("bbbbbbb1f0");
    f.long("ccccccc1f0");
    f.long("0ld00001f0");
    f.entry_with(
        "0ew00001f0",
        "k-0ld00001f0",
        "plain claim again",
        f.now - 40 * DAY,
        json!({"supersedes":"0ld00001f0"}),
    );
    f.lifecycle("ar000001", "archive", Some("ccccccc1f0"), f.now - 10 * DAY);

    let answers = |f: &Fixture| {
        let recall = |query: &str, also: &[String], keys: bool, include_hidden: bool| {
            memory_store::recall_report_with(
                f.root(),
                &memory_store::RecallRequest {
                    query,
                    also,
                    keys,
                    include_hidden,
                },
                &f.ledger,
            )
            .unwrap()
        };
        let also = ["again".to_string()];
        let list = memory_store::list_report_with(f.root(), &f.ledger, None, f.now).unwrap();
        vec![
            recall("plain claim", &[], false, false),
            recall("plain claim", &[], false, true),
            recall("plain", &also, false, false),
            recall("k", &[], true, false),
            list.to_json(),
            json!(list.lean()),
        ]
    };
    // The first recall of the day writes the `hit` rows; warm it so both captures read them.
    answers(&f);
    let before = answers(&f);
    let count = f.count();

    let rows = [
        json!({"id":"pa000001","kind":"parent","entry":"aaaaaaa1f0","parent":"bbbbbbb1f0"}),
        json!({"id":"pa000002","kind":"parent","entry":"ddddddd1f0","parent":"ccccccc1f0"}),
        json!({"id":"pa000003","kind":"parent","entry":"bbbbbbb1f0","parent":"missing0f0"}),
        json!({"id":"pa000004","kind":"parent","entry":"0ld00001f0","parent":"bbbbbbb1f0"}),
        json!({"id":"pa000005","kind":"parent","entry":"nosuchid00","parent":"bbbbbbb1f0"}),
        json!({"id":"pa000006","kind":"parent","entry":"aaaaaaa1f0"}),
        json!({"id":"pa000007","kind":"parent","entry":"aaaaaaa1f0","parent":""}),
        json!({"id":"ta000001","kind":"tag","entry":"aaaaaaa1f0","tag":"area","value":"deploy"}),
        json!({"id":"ta000002","kind":"tag","entry":"ccccccc1f0","tag":"area","value":"x"}),
        json!({"id":"ta000003","kind":"tag","entry":"nosuchid00","tag":"area","value":"x"}),
        json!({"id":"ta000004","kind":"tag","entry":"bbbbbbb1f0","tag":5}),
        json!({"id":"ta000005","kind":"tag"}),
    ];
    for mut row in rows.clone() {
        row["recorded_at"] = json!((f.now - DAY).to_string());
        let id = row["id"].as_str().unwrap().to_string();
        f.query(&format!(
            "INSERT INTO project_memory_lifecycle VALUES ('{}', '{id}', '{row}')",
            f.project()
        ));
    }

    let after = answers(&f);
    assert_eq!(before.len(), after.len());
    for (n, (before, after)) in before.iter().zip(&after).enumerate() {
        assert_eq!(before, after, "answer {n}");
    }
    assert_eq!(f.count(), count + rows.len(), "no row is deleted");
}

/// #52: the verbs are gone, the stored events are not: an older cort may still write `promote`
/// and `drop`. A `drop` still hides; a `promote` changes nothing.
#[test]
fn stored_promote_and_drop_events_still_fold() {
    let f = Fixture::enabled();
    f.due("aaaaaaa1f0");
    f.due("aaaaaaa2f0");
    f.lifecycle("pro00001", "promote", Some("aaaaaaa1f0"), f.now - DAY);
    f.lifecycle("drop0001", "drop", Some("aaaaaaa2f0"), f.now - DAY);
    let v = list_report(&f).to_json();
    assert_eq!(list_entry(&v, "aaaaaaa1f0")["tier"], "rare", "{v}");
    assert_eq!(list_entry(&v, "aaaaaaa2f0")["tier"], "dropped", "{v}");
    let restored = f.plain(Verb::Restore, "aaaaaaa2").unwrap();
    assert_eq!(state(&restored), "active");
}

#[test]
fn list_reads_use_rows_of_visible_active_entries_only() {
    let f = Fixture::enabled();
    f.entry("33333333c3c3", "k-same", "plain claim", f.now - 20 * DAY);
    f.entry_with(
        "44444444d4d4",
        "k-same",
        "plain claim",
        f.now - 20 * DAY,
        json!({"supersedes": "33333333c3c3"}),
    );
    f.entry("55555555e5e5", "k-arch", "plain claim", f.now - 20 * DAY);
    f.plain(Verb::Archive, "55555555").unwrap();
    // A row that does not decode, on the superseded and on the hidden entry.
    for id in ["33333333c3c3", "55555555e5e5"] {
        f.query(&format!(
            "INSERT INTO project_memory_use VALUES ('{}', '{id}', 'not-a-day', 'use')",
            f.project()
        ));
    }
    clear_sent(&f);
    let v = list_report(&f).to_json();
    assert!(v.get("stages").is_none(), "{v}");
    assert_eq!(list_entry(&v, "44444444d4d4")["tier"], "rare", "{v}");
    let joined = use_read_bodies(&f).join("\n");
    assert!(joined.contains("44444444d4d4"), "{joined}");
    assert!(!joined.contains("33333333c3c3"), "{joined}");
    assert!(!joined.contains("55555555e5e5"), "{joined}");
}

#[test]
fn list_with_no_visible_entry_reads_no_use_row() {
    let f = Fixture::enabled();
    f.entry("55555555e5e5", "k-arch", "plain claim", f.now - 20 * DAY);
    f.plain(Verb::Archive, "55555555").unwrap();
    clear_sent(&f);
    let v = list_report(&f).to_json();
    assert_eq!(list_entry(&v, "55555555e5e5")["tier"], "archived", "{v}");
    assert!(use_read_bodies(&f).is_empty());
}
