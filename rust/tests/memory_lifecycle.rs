//! `cort memory promote|archive|drop|restore` and `lifecycle on|off` against the fake transport
//! only; no test touches the network or a shared database.

use cort::lifecycle_store::{
    act_with, act_with_scope, promote_parent_with, render_lean, render_review_lean, review_with,
    review_with_scope, set_parent_with, set_parent_with_scope, switch_with, switch_with_scope,
    tag_with, tag_with_scope, use_with, Release, ReviewScope, Scope, Verb,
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

    /// `entry_under` with extra body fields (a global entry's `origin_project`).
    fn entry_under_with(
        &self,
        project: &str,
        id: &str,
        key: &str,
        claim: &str,
        at_ns: i128,
        extra: Value,
    ) {
        let mut entry = json!({"id":id,"key":key,"claim":claim,"source":format!(".cort-unsourced/{id}"),
            "source_line":1,"source_sha256":"","unsourced":true,"recorded_at":at_ns.to_string()});
        for (k, v) in extra.as_object().unwrap() {
            entry[k] = v.clone();
        }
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

    /// Recorded 20 days ago under a 30-day-old epoch: short-term, expired, due for review.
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

    /// 2b t2: `parent` (`parent: None` clears, as `--none` does).
    fn parent(&self, id: &str, parent: Option<&str>) -> Result<Value, LedgerError> {
        set_parent_with(self.root(), &self.ledger, id, parent, None)
    }

    fn parent_scope(
        &self,
        id: &str,
        parent: Option<&str>,
        scope: Scope,
    ) -> Result<Value, LedgerError> {
        set_parent_with_scope(self.root(), &self.ledger, id, parent, None, scope)
    }

    /// 2b t2: `tag` with raw set/remove arguments, as the CLI collects them.
    fn tag(&self, id: &str, sets: &[&str], removes: &[&str]) -> Result<Value, LedgerError> {
        let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
        let removes: Vec<String> = removes.iter().map(|s| s.to_string()).collect();
        tag_with(self.root(), &self.ledger, id, &sets, &removes, None)
    }

    fn tag_scope(
        &self,
        id: &str,
        sets: &[&str],
        removes: &[&str],
        scope: Scope,
    ) -> Result<Value, LedgerError> {
        let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
        let removes: Vec<String> = removes.iter().map(|s| s.to_string()).collect();
        tag_with_scope(self.root(), &self.ledger, id, &sets, &removes, None, scope)
    }

    /// 2b t2: `promote --parent`.
    fn promote_parent(&self, id: &str, parent: &str) -> Result<Value, LedgerError> {
        promote_parent_with(
            self.root(),
            &self.ledger,
            id,
            parent,
            None,
            Scope::default(),
        )
    }

    fn promote_parent_scope(
        &self,
        id: &str,
        parent: &str,
        scope: Scope,
    ) -> Result<Value, LedgerError> {
        promote_parent_with(self.root(), &self.ledger, id, parent, None, scope)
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

    let v = f.plain(Verb::Promote, "aaaaaaa1").unwrap();
    assert_eq!(state(&v), "long_term");
    assert_eq!(v["entry"]["id"], "aaaaaaa1f0");
    assert_eq!(f.count(), start + 1);

    let v = f.plain(Verb::Archive, "bbbbbbb1").unwrap();
    assert_eq!(state(&v), "archived");
    assert_eq!(f.count(), start + 2);

    let v = f.plain(Verb::Restore, "bbbbbbb1").unwrap();
    assert_eq!(state(&v), "long_term");
    assert_eq!(f.count(), start + 3);

    let v = f.plain(Verb::Drop, "aaaaaaa2").unwrap();
    assert_eq!(state(&v), "dropped");
    assert_eq!(f.count(), start + 4);

    let v = f
        .act(Verb::Restore, "aaaaaaa2", none(), Some("kept after all"))
        .unwrap();
    assert_eq!(state(&v), "short_term");
    assert_eq!(f.count(), start + 5);

    let bodies = f.bodies();
    let kinds: Vec<&str> = bodies
        .iter()
        .filter(|b| b["kind"] != "on")
        .map(|b| b["kind"].as_str().unwrap())
        .collect();
    for kind in ["promote", "archive", "restore", "drop"] {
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
    assert_eq!(writes.len(), 5, "{writes:?}");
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
        ("memory_id_unknown", f.plain(Verb::Promote, "deadbeef")),
        ("memory_id_unknown", f.plain(Verb::Promote, "zz")),
        ("memory_id_ambiguous", f.plain(Verb::Promote, "abcdef01")),
        (
            "memory_entry_superseded",
            f.plain(Verb::Archive, "dddddd01"),
        ),
        (
            "memory_lifecycle_not_allowed",
            f.plain(Verb::Restore, "bbbbbbb1"),
        ),
        (
            "memory_lifecycle_not_allowed",
            f.plain(Verb::Promote, "bbbbbbb1"),
        ),
        (
            "memory_archive_needs_release",
            f.plain(Verb::Archive, "cccccc01"),
        ),
        (
            "memory_archive_needs_release",
            f.plain(Verb::Drop, "cccccc01"),
        ),
        (
            "memory_quote_invalid",
            f.act(Verb::Archive, "cccccc01", quoted(""), None),
        ),
        (
            "memory_release_unexpected",
            f.act(Verb::Promote, "abcdef01aa", quoted("words"), None),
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
            f.act(Verb::Promote, "abcdef01aa", none(), Some(&"n".repeat(301))),
        ),
    ];
    for (code, result) in cases {
        let m = message(result);
        assert!(m.starts_with(code), "wanted {code}: {m}");
    }
    let not_allowed = message(f.plain(Verb::Restore, "bbbbbbb1"));
    assert!(
        not_allowed.contains("state=long_term") && not_allowed.contains("archive"),
        "{not_allowed}"
    );
    // The structured detail an agent acts on.
    let (code, detail) = refusal(f.plain(Verb::Restore, "bbbbbbb1"));
    assert_eq!(code, "memory_lifecycle_not_allowed");
    assert_eq!(detail["state"], "long_term");
    // 2b §2.1: the visible-state allowed lists now name parent/tag too.
    assert_eq!(
        detail["allowed"],
        json!(["archive", "wrong", "parent", "tag"])
    );
    let (code, detail) = refusal(f.plain(Verb::Archive, "dddddd01"));
    assert_eq!(code, "memory_entry_superseded");
    assert_eq!(detail["successor"], "dddddd02");
    let (code, detail) = refusal(f.plain(Verb::Promote, "abcdef01"));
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
    let v = f.plain(Verb::Promote, "aaaaaaa1").unwrap();
    assert_eq!(v["lifecycle_unreadable"], 1);
    assert_eq!(
        render_lean("promote", &v),
        "promoted aaaaaaa1 long_term lifecycle_unreadable=1\n"
    );
}

#[test]
fn entry_output_has_utc_beside_due_and_epoch() {
    let f = Fixture::new();
    f.short("aaaaaaa1");
    let on = switch_with(f.root(), &f.ledger, true, None).unwrap();
    assert!(on["epoch_utc"].as_str().unwrap().ends_with('Z'), "{on}");
    let v = f.plain(Verb::Archive, "aaaaaaa1").unwrap();
    // Hidden entries have no due date; a live one does.
    assert!(v["entry"].get("due_at_utc").is_none());
    let v = f.plain(Verb::Restore, "aaaaaaa1").unwrap();
    let due = v["entry"]["due_at_utc"].as_str().unwrap();
    assert!(due.ends_with('Z') && due.contains('T'), "{v}");
    assert!(v["entry"]["due_at"].is_string());
}

#[test]
fn write_failure_paths() {
    // Post 1 is the read, post 2 the insert, post 3 the read-back.
    let f = Fixture::enabled();
    f.short("aaaaaaa1");
    f.arm(2, Action::ForwardThenTimeout);
    let before = f.count();
    let v = f.plain(Verb::Promote, "aaaaaaa1").unwrap();
    assert_eq!(state(&v), "long_term");
    assert_eq!(f.count(), before + 1);

    f.short("aaaaaaa2");
    f.arm(2, Action::TimeoutOnly);
    let before = f.count();
    match f.plain(Verb::Promote, "aaaaaaa2") {
        Err(LedgerError::NotRecorded { .. }) => {}
        other => panic!("expected NotRecorded, got {other:?}"),
    }
    assert_eq!(f.count(), before);

    f.arm(2, Action::ForwardThenTimeout);
    f.arm(3, Action::ForwardThenTimeout);
    match f.plain(Verb::Promote, "aaaaaaa2") {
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
    for verb in [Verb::Promote, Verb::Archive, Verb::Drop, Verb::Restore] {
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
        state(&f.plain(Verb::Promote, "aaaaaaa1").unwrap()),
        "long_term"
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
    let m = message(f.plain(Verb::Drop, "aaaaaaa1"));
    assert!(m.starts_with("memory_archive_needs_release"), "{m}");
    let v = f
        .act(Verb::Drop, "aaaaaaa1", quoted("not needed"), None)
        .unwrap();
    assert_eq!(state(&v), "dropped");
    let bodies = f.bodies();
    let drop = bodies.iter().find(|b| b["kind"] == "drop").unwrap();
    assert_eq!(drop["quote"], "not needed");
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
fn superseded_by_due_entry_allowed() {
    let f = Fixture::enabled();
    f.entry("aaaaaaa1", "k-user-a", "x", f.now - 45 * DAY);
    f.due("eeeeeee1f0");
    // The target really is due for review, which is the case under test.
    let (data, rows) = f.ledger.read_with_lifecycle(&f.project()).unwrap();
    let view = cort::memory_lifecycle::fold(&data, rows.events, rows.unreadable, f.now, None);
    assert_eq!(
        view.state_of("eeeeeee1f0"),
        Some(cort::memory_lifecycle::State::ShortTermExpired)
    );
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
    let v = f.plain(Verb::Promote, "imported-note").unwrap();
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
    let m = message(f.plain(Verb::Promote, "abcdef01"));
    assert!(m.starts_with("memory_id_ambiguous"), "{m}");
    assert!(m.contains("abcdef01aa") && m.contains("abcdef01bb"), "{m}");
    assert_eq!(f.count(), before);
    let v = f.plain(Verb::Promote, "abcdef01a").unwrap();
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
    assert_eq!(state(&v), "long_term");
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
    let v = f.plain(Verb::Promote, "aaaaaaa1").unwrap();
    let line = render_lean("promote", &v);
    assert_eq!(line, "promoted aaaaaaa1 long_term\n");
    let on = switch_with(f.root(), &f.ledger, false, None).unwrap();
    assert_eq!(render_lean("lifecycle", &on), "lifecycle_off\n");
    let off_again = switch_with(f.root(), &f.ledger, false, None).unwrap();
    assert_eq!(render_lean("lifecycle", &off_again), "unchanged off\n");
    switch_with(f.root(), &f.ledger, true, None).unwrap();
    let on_again = switch_with(f.root(), &f.ledger, true, None).unwrap();
    assert_eq!(render_lean("lifecycle", &on_again), "unchanged on\n");
}

fn ids(v: &Value, field: &str) -> Vec<String> {
    v[field]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

fn review(f: &Fixture, all: bool) -> Value {
    review_with(f.root(), &f.ledger, all, f.now).unwrap()
}

#[test]
fn review_lists_due_oldest_first_with_commands() {
    let f = Fixture::enabled();
    f.short("sssssss1f0");
    f.due("ddddddd1f0");
    // Recorded 70 days ago: long-term, forgetting review due 10 days ago.
    f.entry(
        "fffffff1f0",
        "k-forget",
        "old plain claim",
        f.now - 70 * DAY,
    );
    // Mentions the user, expired 18 days ago: the oldest due entry.
    f.entry("uuuuuuu1f0", "k-user", "the user chose A", f.now - 25 * DAY);
    let v = review(&f, false);
    assert_eq!(v["lifecycle"], "on");
    assert!(v["epoch_utc"].as_str().unwrap().ends_with('Z'));
    assert_eq!(v["counts"]["short_term"], 1, "{v}");
    assert_eq!(v["counts"]["short_term_expired"], 2);
    assert_eq!(v["counts"]["forgetting_candidate"], 1);
    assert_eq!(v["counts"]["archived"], 0);
    assert_eq!(
        ids(&v, "items"),
        ["uuuuuuu1f0", "ddddddd1f0", "fffffff1f0"],
        "{v}"
    );
    assert!(v.get("hidden").is_none());
    let items = v["items"].as_array().unwrap();
    assert_eq!(items[0]["state"], "short_term_expired");
    assert_eq!(items[0]["mentions_user"], true);
    assert_eq!(items[0]["key"], "k-user");
    assert!(items[0]["due_at_utc"].as_str().unwrap().ends_with('Z'));
    assert!(items[0]["recorded_at_utc"].as_str().unwrap().ends_with('Z'));
    let cmds = |i: usize| -> Vec<&str> {
        items[i]["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap())
            .collect()
    };
    assert_eq!(
        cmds(0),
        [
            // `u` is not hex, so the id is named whole.
            "cort memory promote uuuuuuu1f0",
            "cort memory drop uuuuuuu1f0 --superseded-by <id>",
            "cort memory drop uuuuuuu1f0 --quote '<the user's words>'",
        ]
    );
    assert_eq!(
        cmds(1),
        ["cort memory promote ddddddd1", "cort memory drop ddddddd1"]
    );
    assert_eq!(cmds(2), ["cort memory archive fffffff1"]);
    // The plain commands are accepted by the verbs.
    f.plain(Verb::Promote, "ddddddd1").unwrap();
    f.plain(Verb::Archive, "fffffff1").unwrap();
    let again = review(&f, false);
    assert_eq!(ids(&again, "items"), ["uuuuuuu1f0"]);
}

#[test]
fn review_all_adds_hidden_superseded_orphans() {
    let f = Fixture::enabled();
    f.entry("aaaaaaa1f0", "k-a", "the user said so", f.now - 3 * DAY);
    f.entry("bbbbbbb1f0", "k-b", "plain", f.now - 3 * DAY);
    f.entry("ccccccc1f0", "k-c", "old plain", f.now - 3 * DAY);
    f.entry_with(
        "ccccccc2f0",
        "k-c",
        "new plain",
        f.now - 2 * DAY,
        json!({"supersedes":"ccccccc1f0"}),
    );
    f.act(
        Verb::Archive,
        "aaaaaaa1",
        quoted("it is not needed any more"),
        Some("cleanup"),
    )
    .unwrap();
    f.plain(Verb::Drop, "bbbbbbb1").unwrap();
    f.lifecycle("sup00001", "promote", Some("ccccccc1f0"), f.now - DAY);
    f.lifecycle("orph0001", "archive", Some("nosuchentry"), f.now - DAY);
    // A later `drop` on the archived entry is inert: its quote must not be reported.
    let inert = json!({"id":"inert001","kind":"drop","entry":"aaaaaaa1f0","quote":"inert words",
        "recorded_at":(f.now + DAY).to_string()});
    f.query(&format!(
        "INSERT INTO project_memory_lifecycle VALUES ('{}', 'inert001', '{}')",
        f.project(),
        inert.to_string().replace('\'', "''")
    ));
    let plain = review(&f, false);
    assert!(plain.get("hidden").is_none() && plain.get("orphans").is_none());
    assert_eq!(plain["counts"]["archived"], 1);
    assert_eq!(plain["counts"]["dropped"], 1);
    let v = review(&f, true);
    let hidden = v["hidden"].as_array().unwrap();
    assert_eq!(hidden.len(), 2, "{v}");
    let archived = hidden.iter().find(|h| h["id"] == "aaaaaaa1f0").unwrap();
    assert_eq!(archived["state"], "archived");
    assert_eq!(archived["quote"], "it is not needed any more");
    assert_eq!(archived["note"], "cleanup");
    assert_ne!(archived["quote"], "inert words");
    let dropped = hidden.iter().find(|h| h["id"] == "bbbbbbb1f0").unwrap();
    assert_eq!(dropped["state"], "dropped");
    assert!(dropped.get("quote").is_none());
    // Whole-system review labels every `--all` section with its component project (§7.1).
    assert_eq!(
        v["superseded"],
        json!([{"id":"ccccccc1f0","events":1,"project":f.project()}])
    );
    assert_eq!(
        v["orphans"],
        json!([{"id":"orph0001","kind":"archive","entry":"nosuchentry","project":f.project()}])
    );
    let lean = render_review_lean(&v);
    for prefix in ["hidden\t", "superseded\t", "orphan\t"] {
        assert!(
            lean.lines().any(|l| l.starts_with(prefix)),
            "{prefix}: {lean}"
        );
    }
    for line in lean.lines().skip(1) {
        assert!(line.split('\t').all(|c| !c.trim().is_empty()), "{line:?}");
    }
    assert!(
        lean.contains("orphan\torph0001\tarchive\tnosuchentry"),
        "{lean}"
    );
}

/// 2b §5.3/a19: a due item names its effective parent's key; `--all`'s `parentless` lists
/// exactly the visible active entries with a declared parent and no visible ancestor — a
/// hidden parentless entry stays only under `hidden`, and nothing parentless is an orphan.
#[test]
fn review_due_item_parent_and_parentless_section() {
    let f = Fixture::enabled();
    // A long-term parent and a due child under it; a hidden middle parent with no parent of
    // its own; a visible child left under it; a hidden child under it too.
    f.entry("aa000001f0", "parent-key", "parent claim", f.now - 70 * DAY);
    f.entry(
        "bb000001f0",
        "due-child",
        "due child claim",
        f.now - 70 * DAY,
    );
    f.entry("cc000001f0", "mid-key", "mid claim", f.now - 70 * DAY);
    f.entry("dd000001f0", "left-key", "left claim", f.now - 3 * DAY);
    f.entry("ee000001f0", "hid-key", "hid claim", f.now - 3 * DAY);
    let parent_event = |id: &str, child: &str, parent: &str, at: i128| {
        let body = json!({"id":id,"kind":"parent","entry":child,"parent":parent,
            "recorded_at":at.to_string()});
        f.query(&format!(
            "INSERT INTO project_memory_lifecycle VALUES ('{}', '{}', '{}')",
            f.project(),
            id,
            body.to_string().replace('\'', "''")
        ));
    };
    parent_event("pp000001f0", "bb000001f0", "aa000001f0", f.now - 20 * DAY);
    parent_event("pp000002f0", "dd000001f0", "cc000001f0", f.now - 20 * DAY);
    parent_event("pp000003f0", "ee000001f0", "cc000001f0", f.now - 20 * DAY);
    f.lifecycle(
        "ar000001f0",
        "archive",
        Some("cc000001f0"),
        f.now - 10 * DAY,
    );
    f.lifecycle(
        "ar000002f0",
        "archive",
        Some("ee000001f0"),
        f.now - 10 * DAY,
    );
    f.lifecycle(
        "or000001f0",
        "archive",
        Some("nosuchentry"),
        f.now - 10 * DAY,
    );

    let plain = review(&f, false);
    assert!(plain.get("parentless").is_none(), "{plain}");
    let v = review(&f, true);
    let due_child = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "bb000001f0")
        .expect("the due child is due");
    assert_eq!(due_child["parent"], "parent-key", "{due_child}");
    let parentless = v["parentless"].as_array().unwrap();
    assert_eq!(parentless.len(), 1, "{v}");
    let left = &parentless[0];
    assert_eq!(left["id"], "dd000001f0", "{left}");
    assert_eq!(left["id_ref"], "dd000001", "{left}");
    assert_eq!(left["key"], "left-key", "{left}");
    assert_eq!(left["state"], "short_term", "{left}");
    assert_eq!(left["declared_parent"], "cc000001f0", "{left}");
    // The hidden parentless entry is under `hidden` only; no parentless entry is an orphan.
    let hidden_ids: Vec<&str> = v["hidden"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap())
        .collect();
    assert!(hidden_ids.contains(&"ee000001f0"), "{hidden_ids:?}");
    assert!(!hidden_ids.contains(&"dd000001f0"), "{hidden_ids:?}");
    let orphan_entries: Vec<&str> = v["orphans"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["entry"].as_str())
        .collect();
    assert_eq!(orphan_entries, ["nosuchentry"], "{v}");
    // Lean parentless line: the §5.3 five-field shape.
    let lean = render_review_lean(&v);
    let line = lean
        .lines()
        .find(|l| l.starts_with("parentless\t"))
        .expect("one parentless lean line");
    let fields: Vec<&str> = line.split('\t').collect();
    assert_eq!(fields.len(), 5, "{line:?}");
    assert_eq!(fields[1], "dd000001", "{line:?}");
    assert_eq!(fields[4], "cc000001", "{line:?}");
}

#[test]
fn review_commands_use_unique_id_refs() {
    let f = Fixture::enabled();
    // Two ids share their first 8 characters; one id is not hex at all (imported).
    f.due("abcdef01aa");
    f.due("abcdef01bb");
    f.due("ABC-import");
    let v = review(&f, false);
    let refs: Vec<(String, String)> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["id"].as_str().unwrap().to_string(),
                i["commands"][0].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let cmd = |id: &str| refs.iter().find(|(i, _)| i == id).unwrap().1.clone();
    assert_eq!(cmd("abcdef01aa"), "cort memory promote abcdef01a");
    assert_eq!(cmd("abcdef01bb"), "cort memory promote abcdef01b");
    assert_eq!(cmd("ABC-import"), "cort memory promote ABC-import");
    let lean = render_review_lean(&v);
    for r in ["abcdef01a\t", "abcdef01b\t", "ABC-import\t"] {
        assert!(lean.lines().any(|l| l.starts_with(r)), "{r}: {lean}");
    }
    // The printed references are accepted by the verbs.
    f.plain(Verb::Promote, "abcdef01a").unwrap();
    f.plain(Verb::Promote, "ABC-import").unwrap();
}

#[test]
fn review_and_list_report_unreadable_rows() {
    let f = Fixture::enabled();
    f.due("ddddddd1f0");
    f.query(&format!(
        "INSERT INTO project_memory_lifecycle VALUES ('{}', 'bad00001', 'not json')",
        f.project()
    ));
    let v = review(&f, false);
    assert_eq!(v["lifecycle_unreadable"], 1, "{v}");
    assert!(v["lifecycle_hint"]
        .as_str()
        .unwrap()
        .contains("review --all"));
    let lean = render_review_lean(&v);
    assert!(
        lean.lines()
            .next()
            .unwrap()
            .contains(" lifecycle_unreadable=1"),
        "{lean}"
    );
    let report = memory_store::list_report_with(
        f.root(),
        &f.ledger,
        Some(("2026-11-14".to_string(), f.now - 10 * DAY)),
        f.now,
    )
    .unwrap();
    let json = report.to_json();
    assert_eq!(json["lifecycle_unreadable"], 1, "{json}");
    assert!(json["lifecycle_hint"].is_string());
    assert!(
        report
            .lean()
            .lines()
            .next()
            .unwrap()
            .contains(" lifecycle_unreadable=1"),
        "{}",
        report.lean()
    );
}

#[test]
fn review_disabled_reports_off_and_what_if_with_events() {
    let f = Fixture::new();
    f.short("sssssss1f0");
    f.entry("ooooooo1f0", "k-old", "old plain claim", f.now - 70 * DAY);
    f.entry("aaaaaaa1f0", "k-arc", "plain", f.now - 70 * DAY);
    f.lifecycle("arc00001", "archive", Some("aaaaaaa1f0"), f.now - DAY);
    let v = review(&f, true);
    assert_eq!(v["lifecycle"], "off");
    assert!(v["what_if"]
        .as_str()
        .unwrap()
        .contains("what `cort memory lifecycle on` would place today"));
    // epoch = now: the 70-day-old entry is long-term and past its forgetting date.
    assert_eq!(v["counts"]["short_term"], 1, "{v}");
    assert_eq!(v["counts"]["forgetting_candidate"], 1);
    assert_eq!(v["counts"]["archived"], 1);
    assert_eq!(ids(&v, "items"), ["ooooooo1f0"]);
    assert_eq!(ids(&v, "hidden"), ["aaaaaaa1f0"]);
    assert_eq!(
        v["epoch_utc"].as_str().unwrap(),
        cort::memory_tiers::utc_iso(f.now),
        "{v}"
    );
    // The switch is untouched: nothing was written.
    assert_eq!(f.count(), 1);
    // A disabled project offers no commands (the verbs would refuse), but still lists the item.
    assert_eq!(v["items"][0]["commands"], json!([]));
    let lean = render_review_lean(&v);
    assert!(lean.starts_with("review lifecycle=off"), "{lean}");
    assert!(
        lean.lines().any(|l| l.starts_with("ooooooo1f0\t")),
        "{lean}"
    );
}

#[test]
fn review_lean_has_no_empty_field() {
    let f = Fixture::enabled();
    f.entry(
        "uuuuuuu1f0",
        "k\tuser",
        "the user chose A",
        f.now - 25 * DAY,
    );
    f.entry("ddddddd1f0", "k-plain", "plain", f.now - 20 * DAY);
    let v = review(&f, false);
    let lean = render_review_lean(&v);
    let mut lines = lean.lines();
    let header = lines.next().unwrap();
    assert!(
        header.starts_with("review lifecycle=on epoch_utc="),
        "{header}"
    );
    assert!(header.contains(" due=2 "), "{header}");
    assert!(header.contains(" short_term_expired=2"), "{header}");
    let rows: Vec<Vec<&str>> = lines.map(|l| l.split('\t').collect()).collect();
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row.len(), 5, "{row:?}");
        assert!(row.iter().all(|c| !c.trim().is_empty()), "{row:?}");
    }
    assert_eq!(rows[0][0], "uuuuuuu1f0");
    assert_eq!(rows[0][1], "short_term_expired");
    assert_eq!(rows[0][3], "y");
    assert_eq!(rows[0][4], "k user");
    assert_eq!(rows[1][3], "n");
    assert_eq!(rows[1][4], "k-plain");
    // Off: the header says so and no item lines follow.
    let off = Fixture::new();
    let line = render_review_lean(&review(&off, false));
    assert!(
        line.starts_with("review lifecycle=off epoch_utc="),
        "{line}"
    );
    assert_eq!(line.lines().count(), 1);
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

    // Archive/drop/promote FROM wrong are refused, naming restore as the only way back (a4).
    for verb in [Verb::Archive, Verb::Drop, Verb::Promote] {
        let (code, detail) = refusal(f.plain(verb, "aaaaaaa1"));
        assert_eq!(code, "memory_lifecycle_not_allowed", "{verb:?}");
        assert_eq!(detail["state"], "wrong");
        assert_eq!(detail["allowed"], json!(["restore"]));
    }
    assert_eq!(f.count(), start + 1);

    // Restore is the deliberate way back; the wrong event stays in history (a4).
    let v = f.plain(Verb::Restore, "aaaaaaa1").unwrap();
    assert_eq!(state(&v), "short_term");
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
fn mark_wrong_from_archived_lands_wrong_and_review_all_shows_its_quote() {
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

    // review --all: the hidden section shows the wrong entry with its quote (a1, a18),
    // and the counts name the wrong state.
    let report = review_with(f.root(), &f.ledger, true, f.now).unwrap();
    assert_eq!(report["counts"]["wrong"], 1);
    let hidden = report["hidden"].as_array().unwrap();
    assert_eq!(hidden.len(), 1);
    assert_eq!(hidden[0]["id"], "bbbbbbb1f0");
    assert_eq!(hidden[0]["state"], "wrong");
    assert_eq!(hidden[0]["quote"], "never true: see decision.md");
    let lean = render_review_lean(&report);
    assert!(lean.contains(" wrong=1"), "{lean}");
    assert!(lean.contains("hidden\tbbbbbbb1"), "{lean}");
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
    assert_eq!(state(&v), "short_term");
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
fn review_scope_global_lists_only_globals_labelled_with_origin_and_commands() {
    let f = Fixture::enabled();
    let g = memory_store::global_project().to_string();
    f.lifecycle_under(&g, "gon000002", "on", None, f.now - 30 * DAY);
    // A due global (recorded 20 days ago under a 30-day-old epoch) stamped with its origin,
    // a not-yet-due global, and a due caller entry the scoped review must not list.
    f.entry_under_with(
        &g,
        "610b0002f0",
        "k-global-due",
        "plain global claim",
        f.now - 20 * DAY,
        json!({"origin_project": f.project()}),
    );
    f.entry_under(&g, "610b0003f0", "k-global-short", "fresh", f.now - DAY);
    f.due("ddddddd2f0");
    let scoped = review_with_scope(f.root(), &f.ledger, false, f.now, ReviewScope::Global).unwrap();
    assert_eq!(scoped["scope"], "global", "{scoped}");
    assert_eq!(scoped["globals_due"], 1);
    assert_eq!(scoped["lifecycle"], "on");
    assert_eq!(scoped["counts"]["short_term_expired"], 1);
    assert_eq!(scoped["counts"]["short_term"], 1);
    let items = scoped["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{scoped}");
    assert_eq!(items[0]["id"], "610b0002f0");
    assert_eq!(items[0]["scope"], "global");
    assert_eq!(items[0]["origin_project"], f.project());
    assert_eq!(
        items[0]["commands"],
        json!([
            "cort memory promote 610b0002 --scope global",
            "cort memory drop 610b0002 --scope global"
        ])
    );
    // The printed command runs as printed, from this (foreign) root.
    let v = f
        .act_scope(Verb::Promote, "610b0002", none(), None, global())
        .unwrap();
    assert_eq!(state(&v), "long_term");
    // The lean header names the scope and the count, with no empty field.
    let lean = render_review_lean(&scoped);
    assert!(lean.contains("scope=global"), "{lean}");
    assert!(lean.contains("globals_due=1"), "{lean}");
    assert!(lean
        .lines()
        .all(|l| l.split('\t').all(|c| !c.trim().is_empty())));
}

#[test]
fn review_default_merges_enabled_global_dues_once_in_due_order() {
    let f = Fixture::enabled();
    let g = memory_store::global_project().to_string();
    f.lifecycle_under(&g, "gon000003", "on", None, f.now - 30 * DAY);
    // Global due earlier (due_at from its 20-day-old recording under the same epoch shape)
    // than the caller's, so the merged order interleaves by due_at, not by namespace.
    f.entry_under(
        &g,
        "610b0004f0",
        "k-global-old",
        "plain global claim",
        f.now - 25 * DAY,
    );
    f.due("ddddddd3f0"); // recorded 20 days ago
                         // A global forgetting candidate: recorded 70 days ago (due 10 days ago).
    f.entry_under(
        &g,
        "610b0005f0",
        "k-global-forget",
        "old global claim",
        f.now - 70 * DAY,
    );
    let v = review(&f, false);
    assert_eq!(v["globals_due"], 2, "{v}");
    assert_eq!(v["counts"]["short_term_expired"], 2, "{v}");
    assert_eq!(v["counts"]["forgetting_candidate"], 1);
    assert_eq!(
        ids(&v, "items"),
        // due_at order: global-old (recorded -25d, due -18d), caller (-20d, due -13d),
        // global-forget (recorded -70d, candidate due -10d) — one merged order.
        ["610b0004f0", "ddddddd3f0", "610b0005f0"],
        "{v}"
    );
    let items = v["items"].as_array().unwrap();
    assert!(
        items[1].get("scope").is_none(),
        "caller items stay unlabelled: {items:?}"
    );
    assert_eq!(items[0]["scope"], "global");
    assert_eq!(items[2]["scope"], "global");
    assert_eq!(
        items[0]["commands"][0],
        "cort memory promote 610b0004 --scope global"
    );
    assert_eq!(
        items[2]["commands"][0],
        "cort memory archive 610b0005 --scope global"
    );
    // Each entry once: no id repeats across the merged queue.
    let got = ids(&v, "items");
    let mut sorted = got.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(got.len(), sorted.len());
}

#[test]
fn review_default_without_globals_is_the_caller_review() {
    let f = Fixture::enabled();
    f.due("ddddddd4f0");
    let v = review(&f, false);
    assert!(v.get("globals_due").is_none(), "{v}");
    assert!(v.get("scope").is_none());
    assert_eq!(ids(&v, "items"), ["ddddddd4f0"]);
    assert_eq!(v["items"][0]["commands"][0], "cort memory promote ddddddd4");
    assert!(v["items"][0].get("scope").is_none());
}

#[test]
fn review_default_disabled_global_contributes_no_what_if_dues() {
    let f = Fixture::enabled();
    let g = memory_store::global_project().to_string();
    // The global namespace was never switched on: its 70-day-old entry would be a
    // forgetting candidate under a what-if fold, and the default queue counts enabled
    // namespaces only (§6.3 step 3).
    f.entry_under(
        &g,
        "610b0006f0",
        "k-global-off",
        "plain global claim",
        f.now - 70 * DAY,
    );
    let v = review(&f, false);
    assert_eq!(v["globals_due"], 0, "{v}");
    assert!(v["items"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(v["counts"]["short_term_expired"], 0);
    // The scoped review of that same off namespace keeps the caller's what-if posture for
    // the named namespace: labelled off, items present, no settling commands.
    let scoped = review_with_scope(f.root(), &f.ledger, false, f.now, ReviewScope::Global).unwrap();
    assert_eq!(scoped["lifecycle"], "off", "{scoped}");
    assert!(scoped["what_if"]
        .as_str()
        .unwrap()
        .contains("nothing is switched on"));
    assert_eq!(ids(&scoped, "items"), ["610b0006f0"]);
    assert_eq!(scoped["items"][0]["scope"], "global");
    assert!(scoped["items"][0]["commands"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn review_scope_global_all_labels_hidden_globals() {
    let f = Fixture::enabled();
    let g = memory_store::global_project().to_string();
    f.lifecycle_under(&g, "gon000004", "on", None, f.now - 30 * DAY);
    f.entry_under_with(
        &g,
        "610b0007f0",
        "k-global-hidden",
        "the user chose wrongly here",
        f.now - 3 * DAY,
        json!({"origin_project": f.project()}),
    );
    f.act_scope(
        Verb::Archive,
        "610b0007",
        quoted("user said it no longer applies"),
        None,
        global(),
    )
    .unwrap();
    let v = review_with_scope(f.root(), &f.ledger, true, f.now, ReviewScope::Global).unwrap();
    let hidden = v["hidden"].as_array().unwrap();
    assert_eq!(hidden.len(), 1, "{v}");
    assert_eq!(hidden[0]["id"], "610b0007f0");
    assert_eq!(hidden[0]["scope"], "global");
    assert_eq!(hidden[0]["origin_project"], f.project());
    assert_eq!(hidden[0]["quote"], "user said it no longer applies");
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

// ---------------------------------------------------------------------------------------------
// 2c t4: whole-system review — enumeration over every namespace, per-component decode
// isolation, pre-freeze due_at order with display-only scores. Temp transport only.
// ---------------------------------------------------------------------------------------------

fn seed_use(f: &Fixture, project: &str, entry: &str, at_ns: i128, kind: &str) {
    let day = cort::memory_tiers::utc_iso(at_ns)[..10].to_string();
    f.query(&format!(
        "INSERT INTO project_memory_use VALUES ('{project}', '{entry}', '{day}', '{kind}')"
    ));
}

#[test]
fn whole_system_review_lists_third_project_dues_once_with_project_commands() {
    let f = Fixture::enabled();
    let third = "c".repeat(64);
    let sibling = "d".repeat(64);
    f.lifecycle_under(&third, "ton000001", "on", None, f.now - 30 * DAY);
    // An aliased sibling of the third project: one component, folded once (a11).
    f.query(&format!(
        "INSERT INTO project_aliases VALUES ('{sibling}', '{third}', 'now', 'test')"
    ));
    f.entry_under(
        &third,
        "33333331f0",
        "k-third",
        "plain third claim",
        f.now - 70 * DAY,
    );
    f.entry_under(
        &sibling,
        "44444441f0",
        "k-sibling",
        "plain sibling claim",
        f.now - 20 * DAY,
    );
    let v = review(&f, false);
    let got = ids(&v, "items");
    assert_eq!(got.iter().filter(|i| *i == "33333331f0").count(), 1, "{v}");
    assert_eq!(got.iter().filter(|i| *i == "44444441f0").count(), 1, "{v}");
    assert_eq!(v["counts"]["forgetting_candidate"], 1, "{v}");
    assert_eq!(v["counts"]["short_term_expired"], 1, "{v}");
    let items = v["items"].as_array().unwrap();
    let third_item = items.iter().find(|i| i["id"] == "33333331f0").unwrap();
    assert_eq!(third_item["project"], third);
    assert_eq!(
        third_item["commands"],
        json!([format!("cort memory archive 33333331 --project {third}")])
    );
    assert_eq!(third_item["forgetting_candidate"], true);
    assert_eq!(third_item["score_basis"], "unmeasured");
    assert_eq!(third_item["score"], 0.0);
    assert!(third_item["last_activity_utc"]
        .as_str()
        .unwrap()
        .ends_with('Z'));
    let sibling_item = items.iter().find(|i| i["id"] == "44444441f0").unwrap();
    assert_eq!(sibling_item["project"], sibling);
    assert_eq!(
        sibling_item["commands"][0],
        format!("cort memory promote 44444441 --project {sibling}")
    );
    // One component for the alias pair, tallied under its smallest member.
    let tally = &v["counts_by_project"][&third];
    assert_eq!(tally["enabled"], true, "{v}");
    assert_eq!(tally["counts"]["forgetting_candidate"], 1);
    assert_eq!(tally["counts"]["short_term_expired"], 1);
    assert!(v["components"].as_u64().unwrap() >= 2, "{v}");
    // The printed settling command runs as printed, from this foreign root.
    f.act_scope(Verb::Archive, "33333331", none(), None, stored(&third))
        .unwrap();
    let again = review(&f, false);
    assert!(!ids(&again, "items").contains(&"33333331f0".to_string()));
}

#[test]
fn whole_system_review_isolates_corrupt_third_component_but_caller_corruption_aborts() {
    let f = Fixture::enabled();
    f.due("ddddddd9f0");
    let corrupt = "e".repeat(64);
    f.query(&format!(
        "INSERT INTO project_memory VALUES ('{corrupt}', 'badentry01', 'not json')"
    ));
    let v = review(&f, false);
    assert_eq!(ids(&v, "items"), ["ddddddd9f0"], "{v}");
    let unreadable = v["unreadable_components"].as_array().unwrap();
    assert_eq!(unreadable.len(), 1, "{v}");
    assert_eq!(unreadable[0]["project"], corrupt);
    assert!(
        unreadable[0]["error"]
            .as_str()
            .unwrap()
            .contains("invalid remote memory row"),
        "{v}"
    );
    assert_eq!(v["counts_by_project"][&corrupt]["unreadable"], true);

    // The caller's own corrupt component still aborts, exactly as a caller-scoped read did.
    f.query(&format!(
        "INSERT INTO project_memory VALUES ('{}', 'badentry02', 'not json')",
        f.project()
    ));
    match review_with(f.root(), &f.ledger, false, f.now) {
        Err(LedgerError::Message(m)) => {
            assert!(m.contains("invalid remote memory row"), "{m}")
        }
        other => panic!("expected the caller-corrupt review to abort, got {other:?}"),
    }
}

#[test]
fn whole_system_review_enumerates_lifecycle_only_project() {
    let f = Fixture::enabled();
    // No memory rows at all: invisible to a `project_memory`-only enumeration (§7.1 step 1).
    let lifeonly = "f".repeat(64);
    f.lifecycle_under(&lifeonly, "lon000001", "on", None, f.now - 30 * DAY);
    f.lifecycle_under(
        &lifeonly,
        "lor000001",
        "archive",
        Some("nosuchentry"),
        f.now - DAY,
    );
    let v = review(&f, true);
    let tally = &v["counts_by_project"][&lifeonly];
    assert_eq!(tally["enabled"], true, "{v}");
    assert_eq!(tally["entries"], 0, "{v}");
    assert!(v["items"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(
        v["orphans"],
        json!([{"id":"lor000001","kind":"archive","entry":"nosuchentry","project":lifeonly}])
    );
}

#[test]
fn whole_system_review_disabled_third_project_gives_no_dues_but_what_if_counts() {
    let f = Fixture::enabled();
    let third = "a".repeat(64);
    f.entry_under(
        &third,
        "11111119f0",
        "k-third-off",
        "plain claim",
        f.now - 70 * DAY,
    );
    let v = review(&f, false);
    assert!(v["items"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(v["counts"]["forgetting_candidate"], 0, "{v}");
    let tally = &v["counts_by_project"][&third];
    assert_eq!(tally["enabled"], false, "{v}");
    assert_eq!(tally["what_if"], true, "{v}");
    assert_eq!(tally["counts"]["forgetting_candidate"], 1, "{v}");
}

#[test]
fn whole_system_review_orders_by_due_at_not_score_and_shows_unmeasured_score() {
    let f = Fixture::enabled();
    // Due earlier (-40d) but scored high (used yesterday); due later (-10d), never used.
    // Pre-freeze order is due_at (A3): score order would reverse these two.
    f.entry("aaaaaaa9f0", "k-old-used", "plain claim", f.now - 100 * DAY);
    seed_use(&f, &f.project(), "aaaaaaa9f0", f.now - DAY, "use");
    f.entry("bbbbbbb9f0", "k-new-quiet", "plain claim", f.now - 70 * DAY);
    let v = review(&f, false);
    assert_eq!(ids(&v, "items"), ["aaaaaaa9f0", "bbbbbbb9f0"], "{v}");
    let items = v["items"].as_array().unwrap();
    let used = &items[0];
    let quiet = &items[1];
    let yesterday = cort::memory_tiers::utc_iso(f.now - DAY)[..10].to_string();
    assert!(used["score"].as_f64().unwrap() > 0.9, "{used}");
    assert_eq!(quiet["score"], 0.0);
    assert_eq!(used["score_basis"], "unmeasured");
    assert_eq!(quiet["score_basis"], "unmeasured");
    assert_eq!(v["score_basis"], "unmeasured");
    assert!(
        used["last_used_utc"]
            .as_str()
            .unwrap()
            .starts_with(&yesterday),
        "{used}"
    );
    assert!(
        used["last_activity_utc"]
            .as_str()
            .unwrap()
            .starts_with(&yesterday),
        "{used}"
    );
    assert!(quiet.get("last_used_utc").is_none(), "{quiet}");
    assert!(quiet.get("last_hit_utc").is_none(), "{quiet}");
    // The used entry is vetoed out of candidacy; the quiet one is the candidate (a10/a12).
    assert_eq!(used["forgetting_candidate"], false);
    assert_eq!(quiet["forgetting_candidate"], true);
    assert_eq!(v["candidates"], 1);
    let lean = render_review_lean(&v);
    assert!(lean.contains(" score_basis=unmeasured"), "{lean}");
}

#[test]
fn whole_system_review_activity_veto_and_bounded_use_read() {
    let f = Fixture::enabled();
    f.entry("ccccc999f0", "k-hit", "plain claim", f.now - 70 * DAY);
    seed_use(&f, &f.project(), "ccccc999f0", f.now - DAY, "hit");
    f.entry("ddddd999f0", "k-quiet", "plain claim", f.now - 70 * DAY);
    // A use row on a not-due entry: the bounded read must not read it (§7.2).
    f.short("eeeee999f0");
    seed_use(&f, &f.project(), "eeeee999f0", f.now - DAY, "use");
    let v = review(&f, false);
    assert_eq!(ids(&v, "items"), ["ccccc999f0", "ddddd999f0"], "{v}");
    let items = v["items"].as_array().unwrap();
    let yesterday = cort::memory_tiers::utc_iso(f.now - DAY)[..10].to_string();
    assert_eq!(items[0]["state"], "forgetting_candidate");
    assert_eq!(items[0]["forgetting_candidate"], false, "{v}");
    assert!(
        items[0]["last_hit_utc"]
            .as_str()
            .unwrap()
            .starts_with(&yesterday),
        "{items:?}"
    );
    let score = items[0]["score"].as_f64().unwrap();
    assert!(score > 0.4 && score < 0.6, "one fresh hit: {score}");
    assert_eq!(items[1]["forgetting_candidate"], true);
    assert_eq!(v["candidates"], 1);
    assert_eq!(
        v["use_rows_read"], 1,
        "only due entries' rows are read: {v}"
    );
    // Reviewing wrote no use rows of its own.
    assert_eq!(use_rows(&f).len(), 2);
}

#[test]
fn review_short_term_expired_quiet_at_least_sixty_days_is_candidate() {
    // #31: an expired short quiet ≥60d is flagged a forgetting candidate (and counted),
    // while a recently-expired short is not. The fold state stays short_term_expired.
    let f = Fixture::new();
    // Epoch 90d ago: entries recorded after epoch-7d are short-tier, expiring +7d.
    f.lifecycle("on000031", "on", None, f.now - 90 * DAY);
    // Recorded 70d ago: short, expired 63d ago, quiet 70d with no trail.
    f.entry(
        "aaaaaaa31f0",
        "k-old-short-quiet",
        "plain claim",
        f.now - 70 * DAY,
    );
    // Recorded 15d ago: short, expired 8d ago, quiet only 15d.
    f.entry(
        "bbbbbbb31f0",
        "k-recent-short",
        "plain claim",
        f.now - 15 * DAY,
    );
    let v = review(&f, false);
    assert_eq!(ids(&v, "items"), ["aaaaaaa31f0", "bbbbbbb31f0"], "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items[0]["state"], "short_term_expired", "{v}");
    assert_eq!(items[0]["forgetting_candidate"], true, "{v}");
    assert_eq!(items[1]["state"], "short_term_expired", "{v}");
    assert_eq!(items[1]["forgetting_candidate"], false, "{v}");
    assert_eq!(v["candidates"], 1, "{v}");
    // Fold states do not change: no entry became a forgetting_candidate state.
    assert_eq!(v["counts"]["short_term_expired"], 2, "{v}");
    assert_eq!(v["counts"]["forgetting_candidate"], 0, "{v}");
}

#[test]
fn whole_system_review_excludes_wrong_entries_from_dues() {
    let f = Fixture::enabled();
    f.entry("fffff999f0", "k-wrong", "plain claim", f.now - 70 * DAY);
    f.act(Verb::Wrong, "fffff999", quoted("never true"), None)
        .unwrap();
    let v = review(&f, false);
    assert!(v["items"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(v["counts"]["wrong"], 1, "{v}");
    assert_eq!(v["candidates"], 0, "{v}");
    assert_eq!(v["use_rows_read"], 0, "{v}");
}

// ---------------------------------------------------------------------------------------------
// 2c t5: `list` score columns — per-entry unmeasured score display on a lifecycle-enabled
// list, ordering untouched, bounded use read, §3 failure posture. Temp transport only.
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
fn list_scores_show_unmeasured_basis_and_never_reorder() {
    let f = Fixture::enabled();
    // Oldest first is list's order; the newer entry below will outscore the older one.
    f.entry(
        "11111111a1a1",
        "k-old-quiet",
        "plain claim",
        f.now - 100 * DAY,
    );
    f.entry(
        "22222222b2b2",
        "k-new-used",
        "plain claim",
        f.now - 70 * DAY,
    );
    let before: Vec<Value> = list_report(&f).to_json()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].clone())
        .collect();
    seed_use(&f, &f.project(), "22222222b2b2", f.now - DAY, "hit");
    seed_use(&f, &f.project(), "22222222b2b2", f.now - 2 * DAY, "use");
    let report = list_report(&f);
    let v = report.to_json();
    // Adding use rows must not move a single row: score never ranks list (A3, §4.3).
    let after: Vec<Value> = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].clone())
        .collect();
    assert_eq!(before, after, "{v}");
    assert_eq!(after, [json!("11111111a1a1"), json!("22222222b2b2")], "{v}");
    assert_eq!(v["score_basis"], "unmeasured", "{v}");
    assert!(v.get("use_unreadable").is_none(), "{v}");

    let quiet = list_entry(&v, "11111111a1a1");
    assert_eq!(quiet["score"], 0.0, "{quiet}");
    assert_eq!(quiet["score_basis"], "unmeasured", "{quiet}");
    assert!(quiet.get("last_used_utc").is_none(), "{quiet}");
    assert!(quiet.get("last_hit_utc").is_none(), "{quiet}");
    let recorded = cort::memory_tiers::utc_iso(f.now - 100 * DAY)[..10].to_string();
    assert!(
        quiet["last_activity_utc"]
            .as_str()
            .unwrap()
            .starts_with(&recorded),
        "{quiet}"
    );

    let used = list_entry(&v, "22222222b2b2");
    let score = used["score"].as_f64().unwrap();
    assert!(score > 1.0, "fresh hit + fresh use: {used}");
    assert_eq!(used["score_basis"], "unmeasured", "{used}");
    let hit_day = cort::memory_tiers::utc_iso(f.now - DAY)[..10].to_string();
    let use_day = cort::memory_tiers::utc_iso(f.now - 2 * DAY)[..10].to_string();
    assert!(
        used["last_hit_utc"].as_str().unwrap().starts_with(&hit_day),
        "{used}"
    );
    assert!(
        used["last_used_utc"]
            .as_str()
            .unwrap()
            .starts_with(&use_day),
        "{used}"
    );
    // last_activity takes the trail's latest day either kind: the fresher hit.
    assert!(
        used["last_activity_utc"]
            .as_str()
            .unwrap()
            .starts_with(&hit_day),
        "{used}"
    );

    let lean = report.lean();
    let header = lean.lines().next().unwrap();
    assert!(header.contains(" score_basis=unmeasured"), "{lean}");
    // The TSV rows keep their pre-2c eight fields; the lean basis rides the header (t4).
    for row in lean.lines().skip(1) {
        assert_eq!(row.split('\t').count(), 8, "{row:?}");
    }
}

#[test]
fn list_use_read_is_bounded_to_listed_entries() {
    let f = Fixture::enabled();
    f.entry("33333333c3c3", "k-same", "plain claim", f.now - 20 * DAY);
    f.entry_with(
        "44444444d4d4",
        "k-same",
        "plain claim",
        f.now - 10 * DAY,
        json!({"supersedes": "33333333c3c3"}),
    );
    seed_use(&f, &f.project(), "44444444d4d4", f.now - DAY, "use");
    // The superseded entry is not listed; §7.2's bound must keep its row unread.
    seed_use(&f, &f.project(), "33333333c3c3", f.now - DAY, "use");
    clear_sent(&f);
    let v = list_report(&f).to_json();
    assert_eq!(v["entries"].as_array().unwrap().len(), 1, "{v}");
    let listed = list_entry(&v, "44444444d4d4");
    assert!(listed["score"].as_f64().unwrap() > 0.9, "{listed}");
    let bodies = use_read_bodies(&f);
    assert!(!bodies.is_empty(), "the use read never asked");
    let joined = bodies.join("\n");
    assert!(joined.contains("44444444d4d4"), "{joined}");
    assert!(
        !joined.contains("33333333c3c3"),
        "unlisted entry's use row was read: {joined}"
    );
}

#[test]
fn list_hidden_entries_carry_no_score() {
    let f = Fixture::enabled();
    f.entry("55555555e5e5", "k-arch", "plain claim", f.now - 70 * DAY);
    f.entry("66666666f6f6", "k-wrong", "plain claim", f.now - 70 * DAY);
    f.entry("77777777a7a7", "k-live", "plain claim", f.now - 70 * DAY);
    for id in ["55555555e5e5", "66666666f6f6"] {
        seed_use(&f, &f.project(), id, f.now - DAY, "use");
    }
    f.plain(Verb::Archive, "55555555").unwrap();
    f.act(Verb::Wrong, "66666666", quoted("never true"), None)
        .unwrap();
    clear_sent(&f);
    let v = list_report(&f).to_json();
    assert_eq!(list_entry(&v, "55555555e5e5")["tier"], "archived", "{v}");
    assert_eq!(list_entry(&v, "66666666f6f6")["tier"], "wrong", "{v}");
    // §6.3: a hidden entry's trail is kept but inert — scoring skips it, so list shows
    // no score for it (and never read its rows above).
    for id in ["55555555e5e5", "66666666f6f6"] {
        let hidden = list_entry(&v, id);
        for field in ["score", "score_basis", "last_used_utc", "last_hit_utc"] {
            assert!(hidden.get(field).is_none(), "{field}: {hidden}");
        }
    }
    let live = list_entry(&v, "77777777a7a7");
    assert_eq!(live["score"], 0.0, "{live}");
    let joined = use_read_bodies(&f).join("\n");
    assert!(joined.contains("77777777a7a7"), "{joined}");
    assert!(!joined.contains("55555555e5e5"), "{joined}");
    assert!(!joined.contains("66666666f6f6"), "{joined}");
}

#[test]
fn list_use_read_failure_drops_scores_without_failing_the_list() {
    let f = Fixture::enabled();
    f.entry("88888888b8b8", "k-used", "plain claim", f.now - 70 * DAY);
    seed_use(&f, &f.project(), "88888888b8b8", f.now - DAY, "use");
    // Post 1 is the lifecycle read; post 2 is the bounded use read (§3's list posture).
    f.arm(2, Action::TimeoutOnly);
    let report = list_report(&f);
    let v = report.to_json();
    let entry = list_entry(&v, "88888888b8b8");
    assert!(entry.get("score").is_none(), "{entry}");
    assert!(v.get("score_basis").is_none(), "{v}");
    assert_eq!(v["use_unreadable"], 1, "{v}");
    let lean = report.lean();
    let header = lean.lines().next().unwrap();
    assert!(header.contains(" use_unreadable=1"), "{lean}");
    assert!(!header.contains("score_basis"), "{lean}");
}

#[test]
fn list_scores_report_unreadable_use_rows() {
    let f = Fixture::enabled();
    f.entry("99999999c9c9", "k-mixed", "plain claim", f.now - 70 * DAY);
    seed_use(&f, &f.project(), "99999999c9c9", f.now - DAY, "use");
    // A newer build's kind and a non-day: skipped and counted, never fatal (§3).
    f.query(&format!(
        "INSERT INTO project_memory_use VALUES ('{}', '99999999c9c9', '{}', 'peek')",
        f.project(),
        &cort::memory_tiers::utc_iso(f.now - DAY)[..10]
    ));
    f.query(&format!(
        "INSERT INTO project_memory_use VALUES ('{}', '99999999c9c9', 'bogus', 'use')",
        f.project()
    ));
    let report = list_report(&f);
    let v = report.to_json();
    let entry = list_entry(&v, "99999999c9c9");
    assert!(entry["score"].as_f64().unwrap() > 0.9, "{entry}");
    assert_eq!(v["score_basis"], "unmeasured", "{v}");
    assert_eq!(v["use_unreadable"], 2, "{v}");
    let lean = report.lean();
    let header = lean.lines().next().unwrap();
    assert!(header.contains(" use_unreadable=2"), "{lean}");
    assert!(header.contains(" score_basis=unmeasured"), "{lean}");
}

#[test]
fn list_epoch_override_scores_at_now_and_disabled_stays_scoreless() {
    let f = Fixture::enabled();
    f.entry("aaaaaaaa1a1a", "k-used", "plain claim", f.now - 70 * DAY);
    seed_use(&f, &f.project(), "aaaaaaaa1a1a", f.now - DAY, "use");
    // `--epoch` places tiers; the score is still at now, trail included in full.
    let epoch_ns = f.now - 10 * DAY;
    let report = memory_store::list_report_with(
        f.root(),
        &f.ledger,
        Some(("override".to_string(), epoch_ns)),
        f.now,
    )
    .unwrap();
    let v = report.to_json();
    let entry = list_entry(&v, "aaaaaaaa1a1a");
    assert!(entry["score"].as_f64().unwrap() > 0.9, "{entry}");
    assert_eq!(v["score_basis"], "unmeasured", "{v}");
    assert_eq!(v["epoch_utc"], cort::memory_tiers::utc_iso(epoch_ns), "{v}");
    assert!(
        report
            .lean()
            .lines()
            .next()
            .unwrap()
            .contains(" score_basis=unmeasured"),
        "{}",
        report.lean()
    );

    // Disabled, with or without `--epoch`: phase 0 bytes, no score anywhere (a13).
    let g = Fixture::new();
    g.entry("bbbbbbbb2b2b", "k-used", "plain claim", g.now - DAY);
    seed_use(&g, &g.project(), "bbbbbbbb2b2b", g.now - DAY, "use");
    for epoch in [None, Some(("2026-11-14".to_string(), g.now - 10 * DAY))] {
        let report = memory_store::list_report_with(g.root(), &g.ledger, epoch, g.now).unwrap();
        let v = report.to_json();
        let entry = list_entry(&v, "bbbbbbbb2b2b");
        assert!(entry.get("score").is_none(), "{entry}");
        assert!(v.get("score_basis").is_none(), "{v}");
        assert!(v.get("use_unreadable").is_none(), "{v}");
        assert!(!report.lean().contains("score_basis"), "{}", report.lean());
    }
}

#[test]
fn parent_set_clear_and_unchanged() {
    // a3: set writes one parent event; setting the standing pointer (or clearing a
    // clear one) is `unchanged` and writes nothing, `--note` not recorded.
    let f = Fixture::enabled();
    f.short("aaaaaaa1f0");
    f.long("bbbbbbb1f0");
    let before = f.count();

    let v = f.parent("aaaaaaa1", Some("bbbbbbb1")).unwrap();
    assert_eq!(v["outcome"], "parent_set", "{v}");
    assert_eq!(v["entry"]["parent"], "bbbbbbb1f0", "{v}");
    assert_eq!(state(&v), "short_term");
    assert_eq!(v["event"]["kind"], "parent");
    assert_eq!(v["event"]["parent"], "bbbbbbb1f0");
    assert_eq!(f.count(), before + 1);
    assert_eq!(
        render_lean("parent", &v),
        "parent_set aaaaaaa1f0 short_term bbbbbbb1f0\n"
    );

    let v = set_parent_with(
        f.root(),
        &f.ledger,
        "aaaaaaa1f0",
        Some("bbbbbbb1f0"),
        Some("again".into()),
    )
    .unwrap();
    assert_eq!(v["outcome"], "unchanged", "{v}");
    assert_eq!(v["note_recorded"], false, "{v}");
    assert_eq!(v["entry"]["parent"], "bbbbbbb1f0", "{v}");
    assert_eq!(f.count(), before + 1, "an unchanged set writes nothing");

    let v = f.parent("aaaaaaa1", None).unwrap();
    assert_eq!(v["outcome"], "parent_cleared", "{v}");
    assert!(v["entry"].get("parent").is_none(), "{v}");
    assert!(v["event"].get("parent").is_none(), "{v}");
    assert_eq!(f.count(), before + 2);
    assert_eq!(
        render_lean("parent", &v),
        "parent_cleared aaaaaaa1f0 short_term -\n"
    );

    let v = f.parent("aaaaaaa1", None).unwrap();
    assert_eq!(v["outcome"], "unchanged", "{v}");
    assert_eq!(
        f.count(),
        before + 2,
        "clearing a clear parent writes nothing"
    );
}

#[test]
fn parent_target_and_child_refusals_write_nothing() {
    // a4: superseded/hidden/short-term/self targets and a superseded child are
    // refused by name, nothing written.
    let f = Fixture::enabled();
    f.short("aaaaaaa1f0");
    f.short("aaaaaaa2f0");
    f.long("bbbbbbb1f0");
    f.long("bbbbbbb2f0");
    // A supersession keeps the key (the ledger refuses a chain that changes it).
    f.entry("ccccccc1f0", "k-chain", "plain claim", f.now - 45 * DAY);
    f.entry_with(
        "ccccccc2f0",
        "k-chain",
        "plain claim",
        f.now - 40 * DAY,
        json!({"supersedes": "ccccccc1f0"}),
    );

    let before = f.count();
    let (code, detail) = refusal(f.parent("aaaaaaa1", Some("aaaaaaa1f0")));
    assert_eq!(code, "memory_parent_invalid", "{detail}");
    assert_eq!(detail["parent"], "aaaaaaa1f0");

    let (code, detail) = refusal(f.parent("aaaaaaa1", Some("aaaaaaa2")));
    assert_eq!(code, "memory_parent_invalid", "{detail}");
    assert_eq!(detail["parent_state"], "short_term", "{detail}");
    assert!(
        message(f.parent("aaaaaaa1", Some("aaaaaaa2"))).contains("short_term"),
        "the target's state is named"
    );

    let (code, _) = refusal(f.parent("aaaaaaa1", Some("deadbeef")));
    assert_eq!(code, "memory_id_unknown");

    let (code, detail) = refusal(f.parent("aaaaaaa1", Some("ccccccc1")));
    assert_eq!(code, "memory_entry_superseded", "{detail}");
    assert_eq!(detail["successor"], "ccccccc2f0", "{detail}");

    let (code, detail) = refusal(f.parent("ccccccc1", Some("bbbbbbb2")));
    assert_eq!(code, "memory_entry_superseded", "{detail}");
    assert_eq!(f.count(), before, "no refusal above wrote anything");

    // A hidden (archived) target is refused naming its state.
    f.plain(Verb::Archive, "bbbbbbb1").unwrap();
    let before = f.count();
    let (code, detail) = refusal(f.parent("aaaaaaa1", Some("bbbbbbb1")));
    assert_eq!(code, "memory_parent_invalid", "{detail}");
    assert_eq!(detail["parent_state"], "archived", "{detail}");
    assert_eq!(f.count(), before);
}

#[test]
fn parent_cycle_and_depth_refusals_at_write_time() {
    // a5: a write-time cycle is `memory_parent_cycle`; the depth boundary is
    // inclusive — 16 ancestors accepted, a 17th refused `memory_parent_invalid`.
    let f = Fixture::enabled();
    f.long("aaaaaaa1f0");
    f.long("bbbbbbb1f0");
    f.parent("aaaaaaa1", Some("bbbbbbb1")).unwrap();
    let before = f.count();
    let (code, detail) = refusal(f.parent("bbbbbbb1", Some("aaaaaaa1")));
    assert_eq!(code, "memory_parent_cycle", "{detail}");
    assert!(
        detail["chain"].as_array().is_some_and(|c| c.len() >= 2),
        "{detail}"
    );
    assert_eq!(f.count(), before, "a refused cycle writes nothing");
    // B still declares no parent.
    assert_eq!(f.parent("bbbbbbb1", None).unwrap()["outcome"], "unchanged");

    let id = |i: usize| format!("d00000{i:02}");
    for i in 0..=16 {
        f.long(&id(i));
    }
    for i in 1..=15 {
        f.parent(&id(i), Some(&id(i - 1))).unwrap();
    }
    // d15 has 15 ancestors; a child of d15 has 16: accepted.
    f.long("e0000001");
    let v = f.parent("e0000001", Some(&id(15))).unwrap();
    assert_eq!(v["outcome"], "parent_set", "{v}");
    // d16 under d15 has 16 ancestors itself; a child of d16 would have 17: refused.
    f.parent(&id(16), Some(&id(15))).unwrap();
    f.long("e0000002");
    let before = f.count();
    let (code, detail) = refusal(f.parent("e0000002", Some(&id(16))));
    assert_eq!(code, "memory_parent_invalid", "{detail}");
    assert_eq!(
        detail["chain"].as_array().unwrap().len(),
        17,
        "the named chain is the 17 ancestors: {detail}"
    );
    assert_eq!(f.count(), before, "a refused depth writes nothing");
}

#[test]
fn tag_set_remove_mixed_unchanged_and_case() {
    // a7/a9 and §3.3: delta per name, latest wins, counts name what changed; names
    // fold case at write, values keep theirs.
    let f = Fixture::enabled();
    f.long("aaaaaaa1f0");
    let before = f.count();

    let v = f
        .tag("aaaaaaa1", &["Area=Deploy", "env=prod"], &[])
        .unwrap();
    assert_eq!(v["outcome"], "tagged", "{v}");
    assert_eq!(v["tags_set"], 2);
    assert_eq!(v["tags_removed"], 0);
    assert_eq!(
        v["entry"]["tags"],
        json!({"area": "Deploy", "env": "prod"}),
        "{v}"
    );
    assert_eq!(v["events"].as_array().unwrap().len(), 2, "{v}");
    assert!(
        v["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["kind"] == "tag"),
        "{v}"
    );
    assert_eq!(f.count(), before + 2);
    assert_eq!(render_lean("tag", &v), "tagged aaaaaaa1f0 long_term 2 0\n");

    // Mixed set+remove in one call; removing an absent name changes nothing for it.
    let v = f
        .tag("aaaaaaa1", &["area=staging"], &["env", "absentname"])
        .unwrap();
    assert_eq!(v["outcome"], "tagged", "{v}");
    assert_eq!(v["tags_set"], 1);
    assert_eq!(v["tags_removed"], 1);
    assert_eq!(v["entry"]["tags"], json!({"area": "staging"}), "{v}");
    assert_eq!(f.count(), before + 4);

    // Re-setting the standing pair and removing an absent name: unchanged, 0/0.
    let v = f.tag("aaaaaaa1", &["AREA=staging"], &["nope"]).unwrap();
    assert_eq!(v["outcome"], "unchanged", "{v}");
    assert_eq!(v["tags_set"], 0);
    assert_eq!(v["tags_removed"], 0);
    assert_eq!(v["events"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(
        f.count(),
        before + 4,
        "an unchanged tag call writes nothing"
    );
    assert_eq!(
        render_lean("tag", &v),
        "unchanged aaaaaaa1f0 long_term 0 0\n"
    );

    // Value case is significant: Staging is a change from staging.
    let v = f.tag("aaaaaaa1", &["area=Staging"], &[]).unwrap();
    assert_eq!(v["tags_set"], 1, "{v}");
    assert_eq!(v["entry"]["tags"], json!({"area": "Staging"}), "{v}");

    // Remove-only reports `untagged`; trimming applies to name and value alike.
    let v = f.tag("aaaaaaa1", &[" Env = prod "], &["area"]).unwrap();
    assert_eq!(v["outcome"], "tagged", "{v}");
    assert_eq!(v["entry"]["tags"], json!({"env": "prod"}), "{v}");
    let v = f.tag("aaaaaaa1", &[], &["env"]).unwrap();
    assert_eq!(v["outcome"], "untagged", "{v}");
    assert_eq!(v["tags_set"], 0);
    assert_eq!(v["tags_removed"], 1);
    assert!(v["entry"].get("tags").is_none(), "{v}");

    // A call with neither a set nor a removal is refused and writes nothing.
    let before = f.count();
    let (code, _) = refusal(f.tag("aaaaaaa1", &[], &[]));
    assert_eq!(code, "memory_tag_invalid");
    assert_eq!(f.count(), before);
}

#[test]
fn tag_validation_refusals_write_nothing() {
    // a8: every validation lands before any write — including after a valid first
    // name in the same call (the transactional gate for multi-name writes).
    let f = Fixture::enabled();
    f.long("aaaaaaa1f0");
    let before = f.count();
    let cases: Vec<(Vec<String>, Vec<String>, &str)> = vec![
        (vec!["=x".into()], vec![], "memory_tag_invalid"),
        (vec!["x=".into()], vec![], "memory_tag_invalid"),
        (vec!["a b=1".into()], vec![], "memory_tag_invalid"),
        (vec!["a\u{1}=1".into()], vec![], "memory_tag_invalid"),
        (vec!["a=1\u{7}".into()], vec![], "memory_tag_invalid"),
        (vec!["abc".into()], vec![], "memory_tag_invalid"),
        (
            vec!["good=1".into(), "bad name=2".into()],
            vec![],
            "memory_tag_invalid",
        ),
        (
            vec!["a=1".into(), "a=2".into()],
            vec![],
            "memory_tag_invalid",
        ),
        (vec!["a=1".into()], vec!["A".into()], "memory_tag_invalid"),
        (vec!["machine=x".into()], vec![], "memory_tag_reserved"),
        (vec!["source=x".into()], vec![], "memory_tag_reserved"),
        (vec!["harness=x".into()], vec![], "memory_tag_reserved"),
        (vec![], vec!["machine".into()], "memory_tag_reserved"),
        (vec![], vec!["a=b".into()], "memory_tag_invalid"),
        (vec![], vec!["a b".into()], "memory_tag_invalid"),
        (vec![], vec!["".into()], "memory_tag_invalid"),
    ];
    for (sets, removes, code) in &cases {
        let sets: Vec<&str> = sets.iter().map(String::as_str).collect();
        let removes: Vec<&str> = removes.iter().map(String::as_str).collect();
        let (got, detail) = refusal(f.tag("aaaaaaa1", &sets, &removes));
        assert_eq!(got, *code, "{sets:?} {removes:?}: {detail}");
        assert_eq!(f.count(), before, "{sets:?} {removes:?} wrote something");
    }

    // Caps refuse with the bound named (32/64 are unmeasured placeholders, D6).
    let (code, detail) = refusal(f.tag("aaaaaaa1", &[&format!("{}=1", "n".repeat(33))], &[]));
    assert_eq!(code, "memory_tag_invalid");
    assert_eq!(detail["bytes"], 33);
    assert_eq!(detail["limit"], 32);
    assert_eq!(detail["field"], "name");
    let (code, detail) = refusal(f.tag("aaaaaaa1", &[&format!("a={}", "v".repeat(65))], &[]));
    assert_eq!(code, "memory_tag_invalid");
    assert_eq!(detail["bytes"], 65);
    assert_eq!(detail["limit"], 64);
    assert_eq!(detail["field"], "value");
    let m = message(f.tag("aaaaaaa1", &["a=1", "a=2"], &[]));
    assert!(m.starts_with("memory_tag_invalid"), "{m}");
    assert!(m.contains("tag `a` named twice"), "{m}");
    assert_eq!(f.count(), before);

    // The boundaries themselves are accepted.
    let v = f
        .tag(
            "aaaaaaa1f0",
            &[&format!("{}={}", "n".repeat(32), "v".repeat(64))],
            &[],
        )
        .unwrap();
    assert_eq!(v["tags_set"], 1, "{v}");
    assert_eq!(f.count(), before + 1);
}

#[test]
fn parent_and_tag_refuse_hidden_and_wrong_entries() {
    // §3.2: the child must be active and visible; hidden and wrong entries are
    // refused `memory_lifecycle_not_allowed` with the allowed list, as 1a refuses.
    let f = Fixture::enabled();
    f.long("aaaaaaa1f0");
    f.long("bbbbbbb1f0");
    f.plain(Verb::Archive, "aaaaaaa1").unwrap();
    for result in [
        f.parent("aaaaaaa1", Some("bbbbbbb1")),
        f.parent("aaaaaaa1", None),
        f.tag("aaaaaaa1", &["x=1"], &[]),
    ] {
        let (code, detail) = refusal(result);
        assert_eq!(code, "memory_lifecycle_not_allowed", "{detail}");
        assert_eq!(detail["state"], "archived", "{detail}");
    }

    f.plain(Verb::Restore, "aaaaaaa1").unwrap();
    assert_eq!(
        f.tag("aaaaaaa1", &["x=1"], &[]).unwrap()["outcome"],
        "tagged"
    );

    f.act(Verb::Wrong, "aaaaaaa1", quoted("no longer true"), None)
        .unwrap();
    let before = f.count();
    for result in [
        f.parent("aaaaaaa1", Some("bbbbbbb1")),
        f.tag("aaaaaaa1", &["y=2"], &[]),
    ] {
        let (code, detail) = refusal(result);
        assert_eq!(code, "memory_lifecycle_not_allowed", "{detail}");
        assert_eq!(detail["state"], "wrong", "{detail}");
    }
    assert_eq!(f.count(), before);
}

#[test]
fn promote_parent_happy_and_refused_parent_writes_neither() {
    // a2, happy and gated halves: every check before the first write, so a refused
    // parent lands neither event; a good one lands promote then parent.
    let f = Fixture::enabled();
    f.short("aaaaaaa1f0");
    f.short("aaaaaaa2f0");
    f.long("bbbbbbb1f0");
    let before = f.count();

    let (code, detail) = refusal(f.promote_parent("aaaaaaa1", "aaaaaaa2"));
    assert_eq!(code, "memory_parent_invalid", "{detail}");
    assert_eq!(detail["parent_state"], "short_term", "{detail}");
    let (code, _) = refusal(f.promote_parent("aaaaaaa1", "aaaaaaa1f0"));
    assert_eq!(code, "memory_parent_invalid");
    let (code, _) = refusal(f.promote_parent("aaaaaaa1", "deadbeef"));
    assert_eq!(code, "memory_id_unknown");
    assert_eq!(f.count(), before, "a refused parent wrote neither event");

    let v = f.promote_parent("aaaaaaa1", "bbbbbbb1").unwrap();
    assert_eq!(v["outcome"], "promoted", "{v}");
    assert_eq!(state(&v), "long_term");
    assert_eq!(v["entry"]["parent"], "bbbbbbb1f0", "{v}");
    assert_eq!(v["event"]["kind"], "promote", "{v}");
    let kinds: Vec<&str> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["promote", "parent"], "{v}");
    assert_eq!(f.count(), before + 2);
    assert_eq!(
        render_lean("promote", &v),
        "promoted aaaaaaa1f0 long_term\n"
    );

    // An already long-term entry is not promotable: neither event is written.
    let (code, _) = refusal(f.promote_parent("aaaaaaa1", "bbbbbbb1"));
    assert_eq!(code, "memory_lifecycle_not_allowed");
    assert_eq!(f.count(), before + 2);

    // Promote without --parent keeps the 1a shape byte for byte (no `events`).
    let v = f.plain(Verb::Promote, "aaaaaaa2").unwrap();
    assert_eq!(v["outcome"], "promoted", "{v}");
    assert!(v.get("events").is_none(), "{v}");
    assert_eq!(v["event"]["kind"], "promote", "{v}");
}

#[test]
fn promote_parent_second_write_failure_is_named_partial_commit() {
    // a2, partial half (B1): post 1 is the read, post 2 the promote insert, post 3
    // the parent insert. Losing post 3 leaves the entry promoted-but-parentless —
    // a named refusal, never a silent rollback — and the completing command lands.
    let f = Fixture::enabled();
    f.short("aaaaaaa1f0");
    f.long("bbbbbbb1f0");
    let before = f.count();
    f.arm(3, Action::TimeoutOnly);
    match f.promote_parent("aaaaaaa1", "bbbbbbb1") {
        Err(LedgerError::Refused {
            code,
            message,
            detail,
        }) => {
            assert_eq!(code, "memory_parent_not_recorded");
            assert_eq!(detail["id"], "aaaaaaa1f0", "{detail}");
            assert_eq!(detail["promoted"], true, "{detail}");
            assert_eq!(detail["parent_written"], false, "{detail}");
            assert!(
                message.contains("cort memory parent aaaaaaa1f0 bbbbbbb1f0"),
                "{message}"
            );
            // Caller-project promotions keep the bare completing command, unchanged.
            assert!(
                !message.contains("--scope") && !message.contains("--project"),
                "{message}"
            );
        }
        other => panic!("expected the named partial commit, got {other:?}"),
    }
    assert_eq!(
        f.count(),
        before + 1,
        "the promote landed, the parent did not"
    );
    assert_eq!(
        f.bodies().iter().filter(|b| b["kind"] == "parent").count(),
        0,
        "no parent event leaked"
    );

    // The completing command named in the refusal now lands idempotently; the
    // entry stands long-term throughout.
    let v = f.parent("aaaaaaa1", Some("bbbbbbb1")).unwrap();
    assert_eq!(v["outcome"], "parent_set", "{v}");
    assert_eq!(state(&v), "long_term");
    assert_eq!(v["entry"]["parent"], "bbbbbbb1f0", "{v}");

    // A lost parent response that the read-back finds is a success, not a partial:
    // the checked-write rule settles it.
    f.short("aaaaaaa2f0");
    f.long("bbbbbbb2f0");
    let before = f.count();
    f.arm(3, Action::ForwardThenTimeout);
    let v = f.promote_parent("aaaaaaa2", "bbbbbbb2").unwrap();
    assert_eq!(v["events"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(f.count(), before + 2);
}

#[test]
fn promote_parent_partial_completing_command_binds_global_scope() {
    // The bug t7 found: under `--scope global` the named completing command must
    // re-bind the global namespace — bare, it would bind the caller's project and
    // fail (or parent an entry in the wrong ledger). Post 3 is the parent insert,
    // lost exactly as in the caller-project partial test above.
    let f = Fixture::new();
    let g = memory_store::global_project().to_string();
    f.lifecycle_under(&g, "gon000021", "on", None, f.now - 30 * DAY);
    f.entry_under(&g, "610b0020f0", "k-global-child", "plain", f.now - DAY);
    f.entry_under(
        &g,
        "610b0021f0",
        "k-global-parent",
        "plain",
        f.now - 45 * DAY,
    );
    let before = f.count();
    f.arm(3, Action::TimeoutOnly);
    match f.promote_parent_scope("610b0020", "610b0021", global()) {
        Err(LedgerError::Refused {
            code,
            message,
            detail,
        }) => {
            assert_eq!(code, "memory_parent_not_recorded");
            assert_eq!(detail["id"], "610b0020f0", "{detail}");
            assert_eq!(detail["promoted"], true, "{detail}");
            assert_eq!(detail["parent_written"], false, "{detail}");
            assert!(
                message.contains("cort memory parent 610b0020f0 610b0021f0 --scope global"),
                "{message}"
            );
        }
        other => panic!("expected the named partial commit, got {other:?}"),
    }
    assert_eq!(
        f.count(),
        before + 1,
        "the promote landed, the parent did not"
    );

    // The completing command as printed lands, bound to the global namespace.
    let v = f
        .parent_scope("610b0020", Some("610b0021"), global())
        .unwrap();
    assert_eq!(v["outcome"], "parent_set", "{v}");
    assert_eq!(v["entry"]["parent"], "610b0021f0", "{v}");
    let rows = f.query(&format!(
        "SELECT count(*) FROM project_memory_lifecycle WHERE project = '{g}' AND body LIKE '%\"kind\":\"parent\"%'"
    ));
    assert_eq!(count_of(&rows), 1, "{rows}");
}

#[test]
fn promote_parent_partial_completing_command_binds_explicit_project() {
    // Under `--project <stored-id>` the completing command carries that digest
    // verbatim (never re-digested), so it binds the foreign namespace the promote
    // landed in rather than the caller's project.
    let f = Fixture::new();
    let foreign = "b".repeat(64);
    f.lifecycle_under(&foreign, "bon000021", "on", None, f.now - 30 * DAY);
    f.entry_under(
        &foreign,
        "620b0001f0",
        "k-foreign-child",
        "plain",
        f.now - DAY,
    );
    f.entry_under(
        &foreign,
        "620b0002f0",
        "k-foreign-parent",
        "plain",
        f.now - 45 * DAY,
    );
    let before = f.count();
    f.arm(3, Action::TimeoutOnly);
    match f.promote_parent_scope("620b0001", "620b0002", stored(&foreign)) {
        Err(LedgerError::Refused {
            code,
            message,
            detail,
        }) => {
            assert_eq!(code, "memory_parent_not_recorded");
            assert_eq!(detail["id"], "620b0001f0", "{detail}");
            assert_eq!(detail["promoted"], true, "{detail}");
            assert_eq!(detail["parent_written"], false, "{detail}");
            assert!(
                message.contains(&format!(
                    "cort memory parent 620b0001f0 620b0002f0 --project {foreign}"
                )),
                "{message}"
            );
        }
        other => panic!("expected the named partial commit, got {other:?}"),
    }
    assert_eq!(
        f.count(),
        before + 1,
        "the promote landed, the parent did not"
    );

    // The completing command as printed lands under the foreign project id.
    let v = f
        .parent_scope("620b0001", Some("620b0002"), stored(&foreign))
        .unwrap();
    assert_eq!(v["outcome"], "parent_set", "{v}");
    assert_eq!(v["entry"]["parent"], "620b0002f0", "{v}");
    let rows = f.query(&format!(
        "SELECT count(*) FROM project_memory_lifecycle WHERE project = '{foreign}' AND body LIKE '%\"kind\":\"parent\"%'"
    ));
    assert_eq!(count_of(&rows), 1, "{rows}");
    let rows = f.query(&format!(
        "SELECT count(*) FROM project_memory_lifecycle WHERE project = '{}' AND body LIKE '%\"kind\":\"parent\"%'",
        f.project()
    ));
    assert_eq!(
        count_of(&rows),
        0,
        "the parent leaked to the caller: {rows}"
    );
}

#[test]
fn parent_tag_and_promote_parent_refuse_lifecycle_off() {
    // a21 (t2 half): all three write paths refuse `memory_lifecycle_off` and
    // write nothing on a project whose lifecycle is off.
    let f = Fixture::new();
    f.short("aaaaaaa1f0");
    f.long("bbbbbbb1f0");
    for result in [
        f.parent("aaaaaaa1", Some("bbbbbbb1")),
        f.tag("aaaaaaa1", &["x=1"], &[]),
        f.promote_parent("aaaaaaa1", "bbbbbbb1"),
    ] {
        let m = message(result);
        assert!(m.starts_with("memory_lifecycle_off"), "{m}");
        assert!(m.contains("cort memory lifecycle on"), "{m}");
    }
    assert_eq!(f.count(), 0);
}

#[test]
fn parent_and_tag_bind_global_scope_from_a_foreign_root() {
    // --scope global binds the global namespace (the one resolve_scope), so a
    // global child takes a global parent and global tags from any root; the
    // events land under the global project, never the caller's.
    let f = Fixture::new();
    let g = memory_store::global_project().to_string();
    f.lifecycle_under(&g, "gon000009", "on", None, f.now - 30 * DAY);
    f.entry_under(&g, "610b0009f0", "k-global-child", "plain", f.now - DAY);
    f.entry_under(
        &g,
        "610b0010f0",
        "k-global-parent",
        "plain",
        f.now - 45 * DAY,
    );

    let v = f
        .parent_scope("610b0009", Some("610b0010"), global())
        .unwrap();
    assert_eq!(v["outcome"], "parent_set", "{v}");
    assert_eq!(v["entry"]["parent"], "610b0010f0", "{v}");
    let v = f
        .tag_scope("610b0009", &["area=global"], &[], global())
        .unwrap();
    assert_eq!(v["outcome"], "tagged", "{v}");
    assert_eq!(v["entry"]["tags"], json!({"area": "global"}), "{v}");

    for kind in ["parent", "tag"] {
        let rows = f.query(&format!(
            "SELECT count(*) FROM project_memory_lifecycle WHERE project = '{g}' AND body LIKE '%\"kind\":\"{kind}\"%'"
        ));
        assert_eq!(count_of(&rows), 1, "{kind}: {rows}");
        let rows = f.query(&format!(
            "SELECT count(*) FROM project_memory_lifecycle WHERE project = '{}' AND body LIKE '%\"kind\":\"{kind}\"%'",
            f.project()
        ));
        assert_eq!(count_of(&rows), 0, "{kind} leaked to the caller: {rows}");
    }

    // Unbound, the same ids are not in this (off) project's component at all.
    let (code, _) = refusal(f.parent("610b0009", Some("610b0010")));
    assert_eq!(code, "memory_lifecycle_off");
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
    let view = cort::memory_lifecycle::fold(&data, rows.events, rows.unreadable, f.now, None);
    view.entries.get(id).map(|s| s.state.as_str().to_string())
}

/// The entry's folded declared parent under `project`'s component, at the fixture's `now`.
fn fold_parent(f: &Fixture, project: &str, id: &str) -> Option<String> {
    let (data, rows) = f.ledger.read_with_lifecycle(project).unwrap();
    let view = cort::memory_lifecycle::fold(&data, rows.events, rows.unreadable, f.now, None);
    view.entries.get(id).and_then(|s| s.parent.clone())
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
        Some("short_term")
    );
}

/// #34: a parent event written under the current project whose named parent lives on the far
/// side -- the child stays in reach, the parent does not, and the guard must still refuse.
#[test]
fn parent_event_with_parent_on_the_far_side_refuses_reference_moved() {
    let f = Fixture::enabled();
    let old = "4".repeat(64);
    f.entry("c3400002f0", "k-child", "plain claim", f.now - DAY);
    f.entry_under(
        &old,
        "b3400003f0",
        "k-parent",
        "plain claim",
        f.now - 45 * DAY,
    );
    link_old(&f, &old);
    let before = f.count();
    let (racing, inserts) = racing_inserts(&f.inner, remove_alias(&f.inner, f.root(), old.clone()));
    match set_parent_with(f.root(), &racing, "c3400002", Some("b3400003"), None) {
        Err(LedgerError::Refused { code, message, .. }) => {
            assert_eq!(code, "reference_moved", "{message}");
            assert!(message.contains("run it again"), "{message}");
        }
        other => panic!("expected reference_moved, got {other:?}"),
    }
    assert_eq!(f.count(), before, "nothing was written");
    assert_eq!(*inserts.lock().unwrap(), 1);
    link_old(&f, &old);
    assert_eq!(fold_parent(&f, &f.project(), "c3400002f0"), None);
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
    assert_eq!(
        fold_state(&f, &old, "e3400004f0").as_deref(),
        Some("wrong")
    );
}
